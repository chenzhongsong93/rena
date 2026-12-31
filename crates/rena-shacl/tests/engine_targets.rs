//! 校验引擎主循环 + target 展开（批 F T2；详设 §3.3.7 流程五步）

mod common;

use common::validate_str;
use rena_shacl::shape::sh;

const EX: &str = "http://ex.org/";
const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

// 覆盖:测试设计§2.3 SHC-041（targetNode 命中/不命中）
#[test]
fn shc041_target_node_hit() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:in ( :B ) .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].focus_node, common_nn("A"));
    assert_eq!(
        r.results[0].source_constraint_component,
        sh("InConstraintComponent")
    );
    // 目标不命中：targetNode :Z（数据无 :Z 不影响 targetNode——targetNode 直接指定 focus）
    let r2 = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :Z ; sh:in ( :Z ) .\n"
        ),
    );
    assert!(r2.conforms, "targetNode :Z 的值 :Z ∈ in 列表应合规");
}

fn common_nn(local: &str) -> rena_rdf::term::Term {
    rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(format!("{EX}{local}")))
}

// 覆盖:测试设计§2.3 SHC-042（targetClass 直接实例）
#[test]
fn shc042_target_class_direct() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A a :C .\n:B a :D .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:in ( :B ) .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].focus_node, common_nn("A"));
}

// 覆盖:测试设计§2.3 SHC-043（targetClass 经 rdfs:subClassOf 传递闭包，隐式类继承）
#[test]
fn shc043_target_class_subclass_closure() {
    let r = validate_str(
        &format!(
            "@prefix : <{EX}> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             :A a :Sub . :Sub rdfs:subClassOf :Mid . :Mid rdfs:subClassOf :Top .\n"
        ),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :Top ; sh:in ( :B ) .\n"
        ),
    );
    assert!(!r.conforms, "链长 2 的闭包实例应命中 targetClass :Top");
    assert_eq!(r.results[0].focus_node, common_nn("A"));
}

// 覆盖:测试设计§2.3 SHC-044（targetSubjectsOf）
#[test]
fn shc044_target_subjects_of() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p :x .\n:B :q :y .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetSubjectsOf :p ; sh:in ( :B ) .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].focus_node, common_nn("A"));
}

// 覆盖:测试设计§2.3 SHC-045（targetObjectsOf）
#[test]
fn shc045_target_objects_of() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:x :p :A .\n:y :q :B .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetObjectsOf :p ; sh:in ( :B ) .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results[0].focus_node, common_nn("A"));
}

// 覆盖:测试设计§2.3 SHC-046（隐式 class-as-shape：形状同时是 rdfs:Class 实例）
#[test]
fn shc046_implicit_class_as_shape() {
    let r = validate_str(
        &format!(
            "@prefix : <{EX}> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
             :A a :Sub . :Sub rdfs:subClassOf :C .\n"
        ),
        &format!("@prefix : <{EX}> .\n{SH_PRE}:C a rdfs:Class , sh:NodeShape ; sh:in ( :B ) .\n"),
    );
    assert!(!r.conforms, "隐式 targetClass 应命中子类实例 :A");
    assert_eq!(r.results[0].focus_node, common_nn("A"));
    assert_eq!(r.results[0].source_shape, common_nn("C"));
}

// 覆盖:测试设计§2.3 SHC-047（目标不命中 → conforms=true 空报告）
#[test]
fn shc047_target_miss_zero_results() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A a :D .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:in ( :B ) .\n"
        ),
    );
    assert!(r.conforms);
    assert!(r.results.is_empty());
}

// 覆盖:测试设计§2.3 SHC-048（多 target 并集去重）
#[test]
fn shc048_multiple_targets_union() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A a :C .\n:B a :C .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:targetClass :C ; sh:in ( :Z ) .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(
        r.results.len(),
        2,
        "targetNode+targetClass 并集 :A 去重后两 focus"
    );
}

// 覆盖:详设§3.3.10——deactivated 形状整体跳过
#[test]
fn engine_deactivated_shape_skipped() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:deactivated true ; sh:in ( :B ) .\n"
        ),
    );
    assert!(r.conforms);
    assert!(r.results.is_empty());
}

// 覆盖:详设§3.3.10——空 shapes 图 conforms=true 空报告
#[test]
fn engine_empty_shapes_conforms() {
    let r = validate_str(&format!("@prefix : <{EX}> .\n:A :p 1 .\n"), "");
    assert!(r.conforms);
    assert!(r.results.is_empty());
    assert!(!r.truncated);
}

// 覆盖:SHACL 1.1 §3.6.1.1——severity=Warning 的违例同样使 conforms=false
// （severity-001 背书：唯一违例为 Warning 仍期望 conforms=false；评审 C1 反转）
#[test]
fn engine_severity_warning_conforms_false() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:severity sh:Warning ; sh:in ( :B ) .\n"
        ),
    );
    assert!(
        !r.conforms,
        "任何 validation result 即不 conforms（不按 severity 过滤，spec §3.6.1.1）"
    );
    assert_eq!(r.results.len(), 1);
    assert_eq!(r.results[0].severity, sh("Warning"), "severity 值传递保留");
}

// 覆盖:详设§3.3.3——报告条数上限截断 + 标注（conforms 不受截断影响）
#[test]
fn engine_report_truncation() {
    let ds = rena_storage::MemoryDataset::new(1);
    {
        use rena_storage::{Dataset, WriteTx};
        let mut tx = ds.begin_write().expect("begin_write");
        for q in common::parse_quads(&format!(
            "@prefix : <{EX}> .\n:A :p 1 .\n:B :p 2 .\n:C :p 3 .\n"
        )) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = rena_shacl::shape::ShapesGraph::from_quads(&common::parse_quads(&format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :T ; sh:in ( :Z ) .\n"
    )))
    .expect("shapes");
    // 数据补 targetClass 断言
    {
        use rena_storage::{Dataset, WriteTx};
        let mut tx = ds.begin_write().expect("begin_write");
        for q in common::parse_quads(&format!(
            "@prefix : <{EX}> .\n:A a :T .\n:B a :T .\n:C a :T .\n"
        )) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    use rena_shacl::engine::{CoreValidator, ShaclValidator};
    use rena_storage::Dataset;
    let g = ds.default_graph().expect("default_graph");
    let r = CoreValidator::with_max_results(1)
        .validate(&g, &sg)
        .expect("validate");
    assert_eq!(r.results.len(), 1, "max_results=1 截断");
    assert!(r.truncated, "截断标注");
    assert!(
        !r.conforms,
        "截断后报告仍有条目 → conforms=false（results.is_empty() 口径，C1）"
    );
    // has_violation 为消费方 422 过滤辅助（截断不丢 Violation 信号），不参与 conforms 判定
}

// 覆盖:INT-019 前身——NamedGraphView 命名图读视图
#[test]
fn engine_named_graph_view() {
    use rena_shacl::engine::{CoreValidator, NamedGraphView, ShaclValidator};
    use rena_shacl::shape::ShapesGraph;
    use rena_storage::{Dataset, MemoryDataset, WriteTx};
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        // 命名图 :g 内 :A :p 1（默认图无数据）
        for q in common::parse_quads("") {
            tx.insert(&q).expect("insert");
        }
        let quad = rena_rdf::term::Quad {
            g: Some(rena_rdf::term::NamedNode::new(format!("{EX}g"))),
            s: common_nn("A"),
            p: rena_rdf::term::NamedNode::new(format!("{EX}p")),
            o: rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
                lexical: "1".into(),
                datatype: Some(rena_rdf::term::NamedNode::new(
                    "http://www.w3.org/2001/XMLSchema#integer",
                )),
                lang: None,

                dir: None,
            }),
        };
        tx.insert(&quad).expect("insert");
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&common::parse_quads(&format!(
        "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:minCount 2 .\n"
    )))
    .expect("shapes");
    let g = ds.default_graph().expect("default_graph");
    // 默认图视图：:A 无 :p 值，但 :S 无 path（node shape）value_nodes=[:A]，minCount 2 → 违例
    let r_default = CoreValidator::new()
        .validate(&g, &sg)
        .expect("validate default");
    assert!(!r_default.conforms);
    // 命名图视图：同 shapes（node shape 不看图内值差异——minCount 仍违例，
    // 本例断言视图通路：命名图内数据经 quads_in_graph 可见）
    let view = NamedGraphView::new(&g, rena_rdf::term::NamedNode::new(format!("{EX}g")));
    assert_eq!(view.quads(None, None, None).count(), 1, "命名图读视图");
    use rena_storage::Graph;
    let _ = &view as &dyn Graph;
    let r_named = CoreValidator::new()
        .validate(&view, &sg)
        .expect("validate named");
    assert!(!r_named.conforms);
}

// 覆盖:批 F T3 质量评审 Important1（嵌套违例不污染 has_violation/422 信号）
#[test]
fn nested_violation_does_not_pollute_has_violation() {
    // 父形状 sh:severity sh:Info + sh:node 指向的嵌套形状有 Violation 级违例：
    // 嵌套违例被丢弃不进报告（node-001 实证），报告内只有 Info 条目——
    // has_violation 必须为 false（否则 422 消费方在零 Violation 条目下误返 422）；
    // conforms 仍为 false（C1：任何 result 即不 conforms，返回信号不受 record 影响）
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:P a sh:NodeShape ; sh:targetNode :A ; sh:severity sh:Info ; sh:node :N .\n:N a sh:NodeShape ; sh:in ( :B ) .\n"
        ),
    );
    assert!(
        !r.conforms,
        "嵌套不 conforms → 父级产 Info 条目（C1 不受影响）"
    );
    assert_eq!(r.results.len(), 1, "嵌套形状自身违例不进报告");
    assert_eq!(r.results[0].severity, sh("Info"), "报告内只有 Info 条目");
    assert!(
        !r.has_violation,
        "嵌套 Violation 违例被丢弃，不得污染 has_violation（422 信号）"
    );
}

// 覆盖:批 F T3 质量评审 Important1 对照——主路径 Violation 违例照常累计 has_violation
#[test]
fn main_path_violation_sets_has_violation() {
    let r = validate_str(
        &format!("@prefix : <{EX}> .\n:A :p 1 .\n"),
        &format!(
            "@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode :A ; sh:in ( :B ) .\n"
        ),
    );
    assert!(!r.conforms);
    assert_eq!(r.results[0].severity, sh("Violation"));
    assert!(
        r.has_violation,
        "主报告路径的 Violation 违例累计 has_violation"
    );
}

// 覆盖:批 F 终审 C-1（memo 仅服务 conforms 信号路径 + 形状迭代序确定化）
// 场景一：shape S 有 sh:targetClass + minCount 约束，且被 :Outer 经 sh:node 嵌套引用。
// 排序后 :Outer 先于 :S 求值——嵌套 conforms_to（record=false）先缓存 (focus, S) 的
// 违例信号；主循环随后对同一 (focus, S) 的 record=true 求值不得命中 memo 提前返回：
// S 的 minCount 违例条目必在报告中（SHACL §3.6 报告完备性）。测试内循环 8 次重建
// ShapesGraph 求值，结果逐轮一致（形状迭代序确定化，消除 HashMap 随机序漂移）。
#[test]
fn c1_nested_node_eval_does_not_swallow_min_count_violation() {
    use rena_shacl::engine::{CoreValidator, ShaclValidator};
    use rena_shacl::shape::ShapesGraph;
    use rena_storage::{Dataset, MemoryDataset, WriteTx};

    let data = format!("@prefix : <{EX}> .\n:A a :C .\n");
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}\
         :Outer a sh:NodeShape ; sh:targetNode :A ; sh:node :S .\n\
         :S a sh:NodeShape ; sh:targetClass :C ; sh:minCount 2 .\n"
    );
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in common::parse_quads(&data) {
            tx.insert(&q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("default_graph");
    let shape_quads = common::parse_quads(&shapes);
    let mut baseline: Option<Vec<rena_shacl::report::ValidationResult>> = None;
    for round in 0..8 {
        // 每轮重建 ShapesGraph（修复前 HashMap 遍历序逐进程随机，此处锁定确定性）
        let sg = ShapesGraph::from_quads(&shape_quads).expect("shapes 解析");
        let r = CoreValidator::new().validate(&g, &sg).expect("validate");
        assert!(!r.conforms, "round {round}: 存在违例不得判 conforms");
        assert_eq!(
            r.results.len(),
            2,
            "round {round}: :Outer 的 sh:node 违例 + :S 的 minCount 违例共 2 条"
        );
        let min_count_hits = r
            .results
            .iter()
            .filter(|res| {
                res.source_constraint_component == sh("MinCountConstraintComponent")
                    && res.focus_node == common_nn("A")
                    && res.source_shape == common_nn("S")
            })
            .count();
        assert_eq!(
            min_count_hits, 1,
            "round {round}: S 的 minCount 违例条目必在报告中（不得被嵌套先行求值的 memo 吞掉）"
        );
        let node_hits = r
            .results
            .iter()
            .filter(|res| {
                res.source_constraint_component == sh("NodeConstraintComponent")
                    && res.focus_node == common_nn("A")
                    && res.source_shape == common_nn("Outer")
            })
            .count();
        assert_eq!(
            node_hits, 1,
            "round {round}: :Outer 经 sh:node 的违例条目照常入报告"
        );
        // 一致性：与首轮基线逐条一致（求值顺序无关）
        match &baseline {
            Some(base) => assert_eq!(
                &r.results, base,
                "round {round}: 重建 ShapesGraph 后报告须与首轮逐条一致"
            ),
            None => baseline = Some(r.results.clone()),
        }
    }
}

// 覆盖:批 F 终审 C-1（memo 仅服务 conforms 信号路径 + 形状迭代序确定化）
// 场景二：shape X 有 sh:targetClass + sh:property（sh:qualifiedValueShape 嵌套引用
// shape Y），Y 也有 sh:targetClass 命中同一 focus（值节点即 :A 自身）。排序后 :X 先于
// :Y 求值——嵌套 conforms_to 先缓存 (:A, Y) 违例信号，主循环对 Y 的 record=true 求值
// 不得被 memo 吞掉：conforms == false 且 Y 的 minCount 违例入报告（不允许 0 条误判）。
#[test]
fn c1_qualified_value_shape_eval_does_not_swallow_target_shape_violation() {
    let data = format!("@prefix : <{EX}> .\n:A a :C ; :p :A .\n");
    let shapes = format!(
        "@prefix : <{EX}> .\n{SH_PRE}\
         :X a sh:NodeShape ; sh:targetClass :C ; sh:property [ sh:path :p ; sh:qualifiedValueShape :Y ; sh:qualifiedMinCount 1 ] .\n\
         :Y a sh:NodeShape ; sh:targetClass :C ; sh:minCount 2 .\n"
    );
    let r = validate_str(&data, &shapes);
    assert!(!r.conforms, "存在违例不得误判 conforms=true");
    assert_eq!(
        r.results.len(),
        2,
        "X 的 qualifiedMinCount 违例 + Y 的 minCount 违例共 2 条（不允许 0 条/缺条误判）"
    );
    let y_hits = r
        .results
        .iter()
        .filter(|res| {
            res.source_constraint_component == sh("MinCountConstraintComponent")
                && res.focus_node == common_nn("A")
                && res.source_shape == common_nn("Y")
        })
        .count();
    assert_eq!(
        y_hits, 1,
        "Y 的 minCount 违例条目必在报告中（不得被 qualifiedValueShape 嵌套求值的 memo 吞掉）"
    );
    let q_hits = r
        .results
        .iter()
        .filter(|res| {
            res.source_constraint_component == sh("QualifiedMinCountConstraintComponent")
                && res.focus_node == common_nn("A")
        })
        .count();
    assert_eq!(q_hits, 1, "X 的 qualifiedMinCount 违例条目照常入报告");
}

#[test]
fn i152_integer_eval_cx_recursive_cycle_and_h5_named_graph_view_scan_error() {
    use rena_rdf::term::{Literal, Quad, Term};
    use rena_shacl::engine::{CoreValidator, NamedGraphView, ShaclValidator};
    use rena_shacl::error::ShaclError;
    use rena_shacl::shape::ShapesGraph;
    use rena_storage::{Dataset, Graph, MemoryDataset, StorageError, WriteTx};
    use std::sync::atomic::{AtomicBool, Ordering};

    // 1) 非规范化字面量焦点 + 递归 sh:node 环在整数 (u32, u32) EvalCx 下保持精确语义
    let data = format!(
        "@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
         :A :val \"01\"^^xsd:integer, \"1\"^^xsd:integer .\n\
         :NodeLoop :next :NodeLoop .\n"
    );
    let shapes = format!(
        "@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n{SH_PRE}\
         :S a sh:NodeShape ; sh:targetNode :NodeLoop ; sh:node :S ; sh:property [ sh:path :next ; sh:minCount 1 ] .\n\
         :LitShape a sh:NodeShape ; sh:targetNode \"01\"^^xsd:integer ; sh:datatype xsd:integer .\n"
    );
    let r = validate_str(&data, &shapes);
    assert!(r.conforms, "递归自环与非规范化字面量应精确合规");

    // 2) NamedGraphView 原生隔离：默认图有违规三元组但命名图洁净时绝不泄漏 default g_id=0
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        // 默认图写入违规
        for q in common::parse_quads(&format!("@prefix : <{EX}> .\n:Bad a :T .\n")) {
            tx.insert(&q).unwrap();
        }
        // 命名图写入合规
        let ng_clean = rena_rdf::term::NamedNode::new(format!("{EX}cleanG"));
        tx.insert(&Quad {
            g: Some(ng_clean.clone()),
            s: common_nn("Good"),
            p: rena_rdf::term::NamedNode::new(
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_string(),
            ),
            o: common_nn("T"),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(ng_clean.clone()),
            s: common_nn("Good"),
            p: rena_rdf::term::NamedNode::new(format!("{EX}req")),
            o: Term::Literal(Literal {
                lexical: "ok".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let sg = ShapesGraph::from_quads(&common::parse_quads(&format!(
        "@prefix : <{EX}> .\n{SH_PRE}\
         :S a sh:NodeShape ; sh:targetClass :T ; sh:property [ sh:path :req ; sh:minCount 1 ] .\n"
    )))
    .unwrap();
    let g = ds.default_graph().unwrap();
    let view = NamedGraphView::new(&g, rena_rdf::term::NamedNode::new(format!("{EX}cleanG")));
    let report = CoreValidator::new().validate(&view, &sg).unwrap();
    assert!(
        report.conforms,
        "NamedGraphView 必须严格隔离默认图，不泄漏默认图内的 :Bad"
    );

    // 3) H5：NamedGraphView + CoreValidator 底层 take_scan_error() 必须上抛 ShaclError::EvalError
    struct FailingGraph {
        tripped: AtomicBool,
    }
    impl Graph for FailingGraph {
        fn quads(
            &self,
            _s: Option<&Term>,
            _p: Option<&rena_rdf::term::NamedNode>,
            _o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.tripped.store(true, Ordering::SeqCst);
            Box::new(std::iter::empty())
        }
        fn quads_in_graph(
            &self,
            _g: &rena_rdf::term::NamedNode,
            _s: Option<&Term>,
            _p: Option<&rena_rdf::term::NamedNode>,
            _o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.tripped.store(true, Ordering::SeqCst);
            Box::new(std::iter::empty())
        }
        fn named_graphs(&self) -> Box<dyn Iterator<Item = rena_rdf::term::NamedNode> + '_> {
            Box::new(std::iter::empty())
        }
        fn len(&self) -> usize {
            0
        }
        fn take_scan_error(&self) -> Option<StorageError> {
            if self.tripped.load(Ordering::SeqCst) {
                Some(StorageError::Io(std::io::Error::other(
                    "simulated shacl native scan corruption",
                )))
            } else {
                None
            }
        }
    }
    let fg = FailingGraph {
        tripped: AtomicBool::new(false),
    };
    let fview = NamedGraphView::new(&fg, rena_rdf::term::NamedNode::new(format!("{EX}g1")));
    assert!(fview.take_scan_error().is_none());
    let err = CoreValidator::new()
        .validate(&fview, &sg)
        .expect_err("H5 scan error in NamedGraphView must abort validation");
    assert!(matches!(err, ShaclError::EvalError(_)));
}
