//! SHC-169~175 L1 行为锁（批 S T5，ADR-S4/S5）——sh:SPARQLRule 执行面逐锚锁
//!
//! 套件 16 条 sht:Infer 全绿之外的仓内自锁（vendored 套件变更/缺席时语义不退化）：
//! ① 全局规则推新对基图查重（净派生集不含断言三元组）② expectedPredicate 焦点
//! 发现（sh:property 宿主逆查）+ defaultValue「无其他值」含计算值 + 层尾摘除
//! ③ sh:condition 门 + deactivated 跳过 ④ run-once 单轮（fresh bnode 产一止）
//! ⑤ 跨层可见性 ⑥ RuleLimits 迭代守卫 ⑦ sh:tempTriple 终末清扫连同 reified。

mod common;

use common::{parse_quads_star, ShaclSparqlBridge};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::rule::collect_rules;
use rena_shacl::rule_eval::{execute_rules, RuleLimits};
use rena_shacl::shape::ShapesGraph;
use rena_shacl::sparql_eval::SHAPES_GRAPH_IRI;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "PREFIX ex: <http://example.com/ns#>\nPREFIX sh: <http://www.w3.org/ns/shacl#>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

/// 套件装配口径镜像（w3c run_infer_case）：data → 默认图；shapes → $shapesGraph
/// 命名图 + ShapesGraph/RuleSet 自原始 quads 构建
fn run(
    data_ttl: &str,
    shapes_ttl: &str,
    limits: RuleLimits,
) -> rena_shacl::rule_eval::RulesOutcome {
    let data_quads = parse_quads_star(data_ttl);
    let shapes_quads = parse_quads_star(shapes_ttl);
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in &data_quads {
            tx.insert(q).expect("insert data");
        }
        for q in &shapes_quads {
            tx.insert(&Quad {
                g: Some(NamedNode::new(SHAPES_GRAPH_IRI)),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            })
            .expect("insert shapes");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&shapes_quads).expect("shapes 解析");
    let rules = collect_rules(&shapes_quads).expect("规则收集");
    let g = ds.default_graph().expect("default graph");
    execute_rules(&g, &sg, &shapes_quads, &rules, &ShaclSparqlBridge, &limits).expect("规则执行")
}

fn has(out: &rena_shacl::rule_eval::RulesOutcome, s: &str, p: &str, o: &Term) -> bool {
    out.inferred
        .iter()
        .any(|q| q.g.is_none() && q.s == nn(s) && q.p == NamedNode::new(p) && q.o == *o)
}

/// 覆盖：SHC-169 全局规则 + 推新基图查重（global-symmetric 微缩锚——迭代第二轮
/// 把断言三元组逆推回来，不查重则断言项混入净派生集：actual=4/expected=2 回归锚）
#[test]
fn shc169_global_rule_net_derived_excludes_asserted() {
    let data = format!(
        r#"{EX}
ex:friend a ex:SymmetricProperty .
ex:Bob ex:friend ex:Caren .
"#
    );
    let shapes = format!(
        r#"{EX}
ex:SymRule
  a sh:SPARQLRule ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ ?o ?p ?s . }} WHERE {{ ?p a ex:SymmetricProperty . ?s ?p ?o . }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    assert_eq!(
        out.inferred.len(),
        1,
        "净派生仅逆三元组: {:?}",
        out.inferred
    );
    assert!(has(
        &out,
        "http://example.com/ns#Caren",
        "http://example.com/ns#friend",
        &nn("http://example.com/ns#Bob")
    ));
    // 断言三元组不得混入（逆推回基图已有项不推新）
    assert!(!has(
        &out,
        "http://example.com/ns#Bob",
        "http://example.com/ns#friend",
        &nn("http://example.com/ns#Caren")
    ));
}

/// 覆盖：SHC-170 expectedPredicate 焦点发现（property shape 自身无 target——焦点 =
/// sh:property 宿主形状的 target 并集）+ defaultValue 仅「无其他值」（断言值在位
/// 不施加）+ 层尾摘除层前派生（area 三元组不在净派生集）
#[test]
fn shc170_expected_predicate_focus_default_and_layer_sweep() {
    let data = format!(
        r#"{EX}
ex:R1 a ex:Rectangle .          # 无 area → default 1 → small
ex:R2 a ex:Rectangle ; ex:area 500 .  # 断言值在位 → default 不施加 → 不 small
"#
    );
    let shapes = format!(
        r#"{EX}
ex:RectShape
  a sh:NodeShape ;
  sh:targetClass ex:Rectangle ;
  sh:property ex:RectShape-area ;
  sh:rule ex:ComputeSmall .
ex:RectShape-area
  a sh:PropertyShape ;
  sh:path ex:area ;
  sh:defaultValue 1 .
ex:ComputeSmall
  a sh:SPARQLRule ;
  sh:expectedPredicate ex:area ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ $this ex:isSmall true . }}
WHERE {{ $this ex:area ?a . FILTER(?a < 100) }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    let true_lit = Term::Literal(rena_rdf::term::Literal {
        lexical: "true".into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    });
    assert!(
        has(
            &out,
            "http://example.com/ns#R1",
            "http://example.com/ns#isSmall",
            &true_lit
        ),
        "default 1 < 100 → R1 small: {:?}",
        out.inferred
    );
    assert!(
        !has(
            &out,
            "http://example.com/ns#R2",
            "http://example.com/ns#isSmall",
            &true_lit
        ),
        "断言 500 在位 default 不施加 → R2 不 small"
    );
    // 层尾摘除：层前派生的 area 三元组不在净派生集（规则未推得同键）
    assert!(
        !out.inferred
            .iter()
            .any(|q| q.p.0 == "http://example.com/ns#area"),
        "层前派生 area 层尾摘除: {:?}",
        out.inferred
    );
}

/// 覆盖：SHC-171 sh:condition 门（非 deactivated 条件全 conform 方执行）+
/// deactivated 规则跳过（规范执行面明文）
#[test]
fn shc171_condition_gate_and_deactivated_skip() {
    let data = format!(
        r#"{EX}
ex:A a ex:Item ; ex:eligible true .
ex:B a ex:Item .
"#
    );
    let shapes = format!(
        r#"{EX}
ex:ItemShape
  a sh:NodeShape ;
  sh:targetClass ex:Item ;
  sh:rule ex:MarkRule ;
  sh:rule ex:DeadRule .
ex:EligibleShape
  a sh:NodeShape ;
  sh:property [ sh:path ex:eligible ; sh:hasValue true ] .
ex:MarkRule
  a sh:SPARQLRule ;
  sh:condition ex:EligibleShape ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ $this ex:marked true . }} WHERE {{ $this a ex:Item . }}
""" .
ex:DeadRule
  a sh:SPARQLRule ;
  sh:deactivated true ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ $this ex:dead true . }} WHERE {{ $this a ex:Item . }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    let true_lit = Term::Literal(rena_rdf::term::Literal {
        lexical: "true".into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    });
    assert!(
        has(
            &out,
            "http://example.com/ns#A",
            "http://example.com/ns#marked",
            &true_lit
        ),
        "A conform 条件 → 标记"
    );
    assert!(
        !has(
            &out,
            "http://example.com/ns#B",
            "http://example.com/ns#marked",
            &true_lit
        ),
        "B 不 conform → 不标记"
    );
    assert!(
        !out.inferred
            .iter()
            .any(|q| q.p.0 == "http://example.com/ns#dead"),
        "deactivated 规则跳过"
    );
}

/// 覆盖：SHC-172 run-once 单轮（WHERE 位 BNODE() 无参 = 逐调用随机标签
/// （physical.rs rand_u64），iterating 则每轮必产新三元组直触守卫；run-once 恰好产一）
#[test]
fn shc172_run_once_single_iteration() {
    let data = format!(
        r#"{EX}
ex:trigger ex:armed true .
"#
    );
    let shapes = format!(
        r#"{EX}
ex:TickRule
  a sh:SPARQLRule ;
  sh:runOnce true ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ ?r a ex:Tick . }} WHERE {{ ex:trigger ex:armed true . BIND(BNODE() AS ?r) }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    let ticks = out
        .inferred
        .iter()
        .filter(|q| {
            matches!(&q.s, Term::BlankNode(_))
                && q.p.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#type"
                && q.o == nn("http://example.com/ns#Tick")
        })
        .count();
    assert_eq!(
        ticks, 1,
        "run-once 恰好一轮产一枚 fresh bnode: {:?}",
        out.inferred
    );
}

/// 覆盖：SHC-173 跨层可见性（layer 0 产出对 layer 1 规则立即可见）
#[test]
fn shc173_layer_ascending_visibility() {
    let data = format!(
        r#"{EX}
ex:x a ex:Seed .
"#
    );
    let shapes = format!(
        r#"{EX}
ex:Shape0
  a sh:NodeShape ;
  sh:targetClass ex:Seed ;
  sh:rule ex:R0 .
ex:R0
  a sh:SPARQLRule ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ $this ex:stage 1 . }} WHERE {{ $this a ex:Seed . }}
""" .
ex:Shape1
  a sh:NodeShape ;
  sh:targetClass ex:Seed ;
  sh:rule ex:R1 .
ex:R1
  a sh:SPARQLRule ;
  sh:layer 1 ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ $this ex:stage 2 . }} WHERE {{ $this ex:stage 1 . }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    let one = Term::Literal(rena_rdf::term::Literal {
        lexical: "1".into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    });
    let two = Term::Literal(rena_rdf::term::Literal {
        lexical: "2".into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    });
    assert!(has(
        &out,
        "http://example.com/ns#x",
        "http://example.com/ns#stage",
        &one
    ));
    assert!(
        has(
            &out,
            "http://example.com/ns#x",
            "http://example.com/ns#stage",
            &two
        ),
        "layer 1 读 layer 0 产出"
    );
}

/// 覆盖：SHC-174 RuleLimits 迭代守卫（计数器规则每轮净增一条（n+1）——
/// max_iterations 超限 Err，规范认可引擎哨；小限值快速触发）
#[test]
fn shc174_iteration_guard() {
    let data = format!(
        r#"{EX}
ex:c ex:n 0 .
"#
    );
    let shapes = format!(
        r#"{EX}
ex:SpinRule
  a sh:SPARQLRule ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ ex:c ex:n ?m . }} WHERE {{ ex:c ex:n ?v . BIND(?v + 1 AS ?m) }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let data_quads = parse_quads_star(&data);
    let shapes_quads = parse_quads_star(&shapes);
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in &data_quads {
            tx.insert(q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&shapes_quads).expect("shapes 解析");
    let rules = collect_rules(&shapes_quads).expect("规则收集");
    let g = ds.default_graph().expect("default graph");
    let err = execute_rules(
        &g,
        &sg,
        &shapes_quads,
        &rules,
        &ShaclSparqlBridge,
        &RuleLimits {
            max_iterations: 8,
            max_inferred: 1_000_000,
        },
    )
    .expect_err("无限新增规则须触发守卫");
    assert!(
        err.to_string().contains("迭代超守卫"),
        "守卫消息命中，实际 {err}"
    );
}

/// 覆盖：SHC-175 sh:tempTriple 终末清扫（temp reifier 语句连同其 reified 三元组
/// 摘除；规则推得的其他三元组保留——temp-triples-example 微缩锚；bnode 产规则
/// 挂 sh:runOnce true 镜像套件形态——BNODE() 无参逐调用随机标签，iterating 必爆守卫）
#[test]
fn shc175_temp_triple_sweep() {
    let data = format!(
        r#"{EX}
ex:P1 ex:child ex:P2 .
"#
    );
    let shapes = format!(
        r#"{EX}
ex:OffspringRule
  a sh:SPARQLRule ;
  sh:runOnce true ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{
  ?r sh:tempTriple true .
  ?r rdf:reifies ?tt .
}}
WHERE {{
  ex:P1 ex:child ?c .
  BIND (BNODE() AS ?r) .
  BIND (TRIPLE(ex:P1, ex:offspring, ?c) AS ?tt) .
}}
""" .
ex:KeepRule
  a sh:SPARQLRule ;
  sh:prefixes ex: ;
  sh:construct """
CONSTRUCT {{ ex:P1 ex:hasChild true . }} WHERE {{ ex:P1 ex:child ?c . }}
""" .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    let true_lit = Term::Literal(rena_rdf::term::Literal {
        lexical: "true".into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    });
    assert!(
        has(
            &out,
            "http://example.com/ns#P1",
            "http://example.com/ns#hasChild",
            &true_lit
        ),
        "非临时推得保留"
    );
    assert!(
        !out.inferred
            .iter()
            .any(|q| q.p.0 == "http://example.com/ns#offspring"),
        "临时 reified 三元组摘除: {:?}",
        out.inferred
    );
    assert!(
        !out.inferred
            .iter()
            .any(|q| q.p.0 == "http://www.w3.org/ns/shacl#tempTriple")
            && !out
                .inferred
                .iter()
                .any(|q| { q.p.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies" }),
        "temp reifier 语句群摘除: {:?}",
        out.inferred
    );
}

/// Issue #107 问题二实证：`<urn:x:targetProp>` 无 `/`/`#` URN 参数的 `sh:SPARQLRuleTemplate`
/// 须正确预绑 `$targetProp` 并生成目标谓语三元组。
#[test]
fn issue_107_sparql_rule_template_with_urn_parameter_name_executes() {
    let data = format!(
        r#"{EX}
ex:Item1 a ex:Item ; ex:source "hello" .
"#
    );
    let shapes = format!(
        r#"{EX}
<urn:x:CopyPropTemplate>
  a sh:SPARQLRuleTemplate ;
  sh:prefixes ex: ;
  sh:parameter [ sh:path <urn:x:targetProp> ; sh:nodeKind sh:IRI ] ;
  sh:construct """
CONSTRUCT {{ $this $targetProp ?v . }}
WHERE {{ $this ex:source ?v . }}
""" .
ex:ItemShape
  a sh:NodeShape ;
  sh:targetClass ex:Item ;
  sh:rule [
    a <urn:x:CopyPropTemplate> ;
    <urn:x:targetProp> ex:copied ;
  ] .
ex: sh:declare [ sh:prefix "ex" ; sh:namespace "http://example.com/ns#" ] .
"#
    );
    let out = run(&data, &shapes, RuleLimits::default());
    assert!(
        has(
            &out,
            "http://example.com/ns#Item1",
            "http://example.com/ns#copied",
            &Term::Literal(rena_rdf::term::Literal {
                lexical: "hello".into(),
                datatype: None,
                lang: None,
                dir: None,
            })
        ),
        "$targetProp 须从 <urn:x:targetProp> 正确绑定为 ex:copied: {:?}",
        out.inferred
    );
}
