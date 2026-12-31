//! Issue #152 `T-10`/`T-11`/`T-12` SHACL 依赖计划编译与增量维护测试

mod common;

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::incremental::{
    IncrementalEvalOutcome, IncrementalSafety, IncrementalShaclSession, ReversePathExpr,
    ShaclDelta, ShapeDependencyPlan,
};
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

const EX: &str = "http://ex.org/";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";
const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const RDFS_SUBCLASS: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn iri(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn triple(s: Term, p: NamedNode, o: Term) -> (Term, NamedNode, Term) {
    (s, p, o)
}

fn apply_mem_delta(ds: &MemoryDataset, delta: &ShaclDelta) {
    let mut tx = ds.begin_write().unwrap();
    for (s, p, o) in &delta.removed {
        tx.remove(&Quad::triple(s.clone(), p.clone(), o.clone()))
            .unwrap();
    }
    for (s, p, o) in &delta.inserted {
        tx.insert(&Quad::triple(s.clone(), p.clone(), o.clone()))
            .unwrap();
    }
    tx.commit().unwrap();
}

#[test]
fn t005_shape_dependency_plan_classification_and_recursive_invert() {
    // 1) 安全递归路径 p1 / p2 + ^p3 + Inverse(Sequence) + 复合形状 + Equals + Class
    let safe_ttl = format!(
        "@prefix : <{EX}> .\n@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n{SH_PRE}\
         :Root a sh:NodeShape ; sh:targetClass :Person ;\n\
           sh:property [\n\
             sh:path ( :p1 [ sh:inversePath :p2 ] [ sh:oneOrMorePath :p3 ] ) ;\n\
             sh:node :Inner ;\n\
             sh:equals :otherProp ;\n\
           ] ;\n\
           sh:property [\n\
             sh:path :tag ;\n\
             sh:qualifiedValueShape :TagShape ; sh:qualifiedMinCount 1 ; sh:qualifiedValueShapesDisjoint true ;\n\
             sh:someValue :TagShape ;\n\
           ] .\n\
         :Inner a sh:NodeShape ; sh:property [ sh:path [ sh:inversePath ( :a :b ) ] ; sh:class :Org ] .\n\
         :TagShape a sh:NodeShape ; sh:minLength 2 .\n"
    );
    let sg_safe = ShapesGraph::from_quads(&common::parse_quads(&safe_ttl)).unwrap();
    let plan = ShapeDependencyPlan::compile(&sg_safe);
    assert_eq!(plan.safety, IncrementalSafety::IncrementalSafe);
    assert!(plan.watch_subclass_of);
    assert!(plan.pred_triggers.contains_key(&nn("p1")));
    assert!(plan.pred_triggers.contains_key(&nn("p2")));
    assert!(plan.pred_triggers.contains_key(&nn("p3")));
    assert!(plan.pred_triggers.contains_key(&nn("a")));
    assert!(plan.pred_triggers.contains_key(&nn("b")));
    assert!(plan.pred_triggers.contains_key(&nn("otherProp")));
    assert!(plan
        .pred_triggers
        .contains_key(&NamedNode::new(RDF_TYPE.to_string())));

    // 验证 otherProp 挂载在 P_to_focus 上而非 p1/p2/p3 之后：对 Root 而言 otherProp 的 prefix_back_path 为 None
    let other_trigs = &plan.pred_triggers[&nn("otherProp")];
    assert!(other_trigs
        .iter()
        .any(|t| t.shape_id == iri("Root") && t.prefix_back_path.is_none()));
    // 验证嵌套 Inner 的 `:a` 逆前缀包含 p3 -> p2 -> p1
    let a_trigs = &plan.pred_triggers[&nn("a")];
    assert!(a_trigs.iter().any(|t| {
        t.shape_id == iri("Root")
            && matches!(t.prefix_back_path, Some(ReversePathExpr::Sequence(_)))
    }));

    // 2) 全量回退门控：逐个验证 12 类 ForceFull 特征（含 SparqlComponent 与 SparqlSelect 双臂）
    let force_cases = [
        ("sh_sparql", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:sparql [ sh:select \"SELECT ?this WHERE {{ ?this :p ?v }}\" ] .")),
        ("sparql_component", format!("@prefix : <{EX}> .\n{SH_PRE}\
            :Comp a sh:ConstraintComponent ; sh:parameter [ sh:path :minV ] ; sh:validator [ a sh:SPARQLAskValidator ; sh:ask \"ASK {{ FILTER (?this != :bad) }}\" ] .\n\
            :S a sh:NodeShape ; sh:targetClass :C ; :minV 1 .")),
        ("closed", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:closed true .")),
        ("closed_by_types", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:closed sh:ByTypes .")),
        ("target_select", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetNode [ sh:select \"SELECT ?this WHERE {{ ?this a :C }}\" ] ; sh:minCount 1 .")),
        ("target_where", format!("@prefix : <{EX}> .\n{SH_PRE}:W a sh:NodeShape ; sh:nodeKind sh:IRI .\n:S a sh:NodeShape ; sh:targetWhere :W .")),
        ("condition", format!("@prefix : <{EX}> .\n{SH_PRE}:Cnd a sh:NodeShape ; sh:nodeKind sh:IRI .\n:S a sh:NodeShape ; sh:targetClass :C ; sh:condition :Cnd .")),
        ("deactivated_select", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:deactivated [ sh:select \"ASK {{ }}\" ] .")),
        ("values_expr", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:property [ sh:path :p ; sh:values [ sh:select \"SELECT ?value WHERE {{ ?this :p ?value }}\" ] ] .")),
        ("expression", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:expression [ ] .")),
        ("unique_values_for", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:uniqueValuesFor ( :p ) .")),
        ("member_shape", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:property [ sh:path :p ; sh:memberShape :M ] .\n:M a sh:NodeShape .")),
        ("reifier_shape", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:property [ sh:path :p ; sh:reifierShape :R ] .\n:R a sh:NodeShape .")),
        ("recursive_shape", format!("@prefix : <{EX}> .\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ; sh:node :S .")),
        ("sh_rules", format!("@prefix : <{EX}> .\n{SH_PRE}:G sh:entailment sh:Rules .\n:S a sh:NodeShape ; sh:targetClass :C .")),
    ];
    for (label, ttl) in force_cases {
        let sg = ShapesGraph::from_quads(&common::parse_quads(&ttl)).unwrap();
        let p = ShapeDependencyPlan::compile(&sg);
        assert!(
            matches!(p.safety, IncrementalSafety::ForceFull(_)),
            "{label}: 必须判定 ForceFull，实得 {:?}",
            p.safety
        );
    }
}

#[test]
fn t006_fallback_guards_subclass_list_reifies_and_limits() {
    let ds = MemoryDataset::new(1);
    apply_mem_delta(
        &ds,
        &ShaclDelta {
            removed: vec![],
            inserted: vec![
                triple(iri("c1"), NamedNode::new(RDF_FIRST), iri("a")),
                triple(
                    iri("c1"),
                    NamedNode::new(RDF_REST),
                    Term::NamedNode(NamedNode::new(RDF_NIL)),
                ),
                triple(iri("x1"), NamedNode::new(RDF_TYPE), iri("T")),
                triple(iri("x1"), nn("lst"), iri("c1")),
            ],
        },
    );
    let shapes_ttl = format!(
        "@prefix : <{EX}> .\n@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .\n{SH_PRE}\
         :S a sh:NodeShape ; sh:targetClass :T ;\n\
           sh:property [ sh:path :lst ; sh:minListLength 1 ] ;\n\
           sh:property [ sh:path rdf:reifies ; sh:maxCount 2 ] .\n"
    );
    let sg = ShapesGraph::from_quads(&common::parse_quads(&shapes_ttl)).unwrap();
    let plan = ShapeDependencyPlan::compile(&sg);
    assert!(plan.watch_subclass_of);
    assert!(plan.watch_rdf_list);
    let reifies_trigs = &plan.pred_triggers[&NamedNode::new(RDF_REIFIES)];
    assert!(
        reifies_trigs.iter().all(|t| t.reify_anchor_mode.is_none()),
        "sh:path rdf:reifies 保留 None"
    );

    let validator = CoreValidator::new();
    let g = ds.default_graph().unwrap();
    let mut sess = IncrementalShaclSession::from_baseline(&g, &sg, &validator).unwrap();

    // subClassOf 变动触发 FallbackFull
    let sub_delta = ShaclDelta {
        removed: vec![],
        inserted: vec![triple(iri("SubT"), NamedNode::new(RDFS_SUBCLASS), iri("T"))],
    };
    apply_mem_delta(&ds, &sub_delta);
    let g = ds.default_graph().unwrap();
    let out_sub = sess.apply_delta(&g, &sg, &validator, &sub_delta).unwrap();
    assert!(matches!(
        out_sub,
        IncrementalEvalOutcome::FallbackFull { .. }
    ));

    // rdf:first 变动在 list 约束下触发 FallbackFull
    let list_delta = ShaclDelta {
        removed: vec![],
        inserted: vec![triple(iri("c2"), NamedNode::new(RDF_FIRST), iri("b"))],
    };
    apply_mem_delta(&ds, &list_delta);
    let g = ds.default_graph().unwrap();
    let out_list = sess.apply_delta(&g, &sg, &validator, &list_delta).unwrap();
    assert!(matches!(
        out_list,
        IncrementalEvalOutcome::FallbackFull { .. }
    ));

    // delta 超 max_delta_triples (2048) 触发 FallbackFull
    let mut big_delta = ShaclDelta::default();
    for i in 0..2050 {
        big_delta
            .inserted
            .push(triple(iri(&format!("n{i}")), nn("other"), iri("v")));
    }
    let out_big = sess.apply_delta(&g, &sg, &validator, &big_delta).unwrap();
    assert!(matches!(
        out_big,
        IncrementalEvalOutcome::FallbackFull { .. }
    ));
}

#[test]
fn t009_incremental_session_2hop_ghost_cleanup_truncation_and_100step_oracle() {
    let shapes_ttl = format!(
        "@prefix : <{EX}> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n{SH_PRE}\
         :Person a sh:NodeShape ; sh:targetClass :P ; sh:targetSubjectsOf :nick ;\n\
           sh:property [ sh:path ( :dept :lead ) ; sh:minCount 1 ; sh:node :LeadShape ] ;\n\
           sh:property [ sh:path :age ; sh:datatype xsd:integer ; sh:maxCount 1 ] .\n\
         :LeadShape a sh:NodeShape ; sh:property [ sh:path :code ; sh:minLength 2 ] .\n\
         :ImpClass a rdfs:Class, sh:NodeShape ; sh:property [ sh:path :tag ; sh:minCount 1 ] .\n"
    );
    let sg = ShapesGraph::from_quads(&common::parse_quads(&shapes_ttl)).unwrap();
    let validator = CoreValidator::new();

    // 1) 焦点脱靶清理子 PropertyShape 幽灵违例不残留、不误伤同胞
    let ds = MemoryDataset::new(1);
    let d1 = ShaclDelta {
        removed: vec![],
        inserted: vec![
            triple(iri("p1"), NamedNode::new(RDF_TYPE), iri("P")),
            triple(iri("p2"), NamedNode::new(RDF_TYPE), iri("P")),
        ],
    };
    apply_mem_delta(&ds, &d1);
    let g = ds.default_graph().unwrap();
    let mut sess = IncrementalShaclSession::from_baseline(&g, &sg, &validator).unwrap();
    assert_eq!(sess.baseline_report().results.len(), 2);

    // 仅删 p1 的 rdf:type，保留 p2 违例
    let d2 = ShaclDelta {
        removed: vec![triple(iri("p1"), NamedNode::new(RDF_TYPE), iri("P"))],
        inserted: vec![],
    };
    apply_mem_delta(&ds, &d2);
    let g = ds.default_graph().unwrap();
    let out = sess.apply_delta(&g, &sg, &validator, &d2).unwrap();
    let report = match out {
        IncrementalEvalOutcome::Incremental { report, .. } => report,
        IncrementalEvalOutcome::FallbackFull { .. } => panic!("expected incremental"),
    };
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].focus_node, iri("p2"));

    // 2) truncated 回退全量保证一致
    let mut trunc_sess =
        IncrementalShaclSession::from_baseline(&g, &sg, &CoreValidator::with_max_results(1))
            .unwrap();
    let d3 = ShaclDelta {
        removed: vec![],
        inserted: vec![triple(iri("p3"), NamedNode::new(RDF_TYPE), iri("P"))],
    };
    apply_mem_delta(&ds, &d3);
    let g = ds.default_graph().unwrap();
    let out_trunc = trunc_sess
        .apply_delta(&g, &sg, &CoreValidator::with_max_results(1), &d3)
        .unwrap();
    assert!(matches!(
        out_trunc,
        IncrementalEvalOutcome::FallbackFull { .. }
    ));

    // 3) 100 步随机增删与全量 CoreValidator 100% 集合对拍
    let ds_rand = MemoryDataset::new(1);
    let g0 = ds_rand.default_graph().unwrap();
    let mut rand_sess = IncrementalShaclSession::from_baseline(&g0, &sg, &validator).unwrap();
    let people = ["p0", "p1", "p2", "p3", "p4"];
    let depts = ["d0", "d1", "d2"];
    let leads = ["l0", "l1"];
    let mut lcg: u64 = 0x05EE_D152_u64;
    let mut next_u = || -> usize {
        lcg = lcg
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (lcg >> 32) as usize
    };
    let mut live_quads: HashSet<Quad> = HashSet::new();
    for step in 0..100 {
        let mut delta = ShaclDelta::default();
        let choice = next_u() % 6;
        let p = iri(people[next_u() % people.len()]);
        let d = iri(depts[next_u() % depts.len()]);
        let l = iri(leads[next_u() % leads.len()]);
        let candidate = match choice {
            0 => triple(p, NamedNode::new(RDF_TYPE), iri("P")),
            1 => triple(p, nn("dept"), d),
            2 => triple(d, nn("lead"), l),
            3 => triple(
                l,
                nn("code"),
                Term::Literal(Literal {
                    lexical: if next_u() % 2 == 0 {
                        "ok".into()
                    } else {
                        "x".into()
                    },
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ),
            4 => triple(p, nn("nick"), iri("n")),
            _ => triple(p, NamedNode::new(RDF_TYPE), iri("ImpClass")),
        };
        let q = Quad::triple(
            candidate.0.clone(),
            candidate.1.clone(),
            candidate.2.clone(),
        );
        if live_quads.contains(&q) && next_u() % 2 == 0 {
            live_quads.remove(&q);
            delta.removed.push(candidate);
        } else if live_quads.insert(q) {
            delta.inserted.push(candidate);
        }
        apply_mem_delta(&ds_rand, &delta);
        let snap = ds_rand.default_graph().unwrap();
        let inc_report = match rand_sess
            .apply_delta(&snap, &sg, &validator, &delta)
            .unwrap()
        {
            IncrementalEvalOutcome::Incremental { report, .. }
            | IncrementalEvalOutcome::FallbackFull { report, .. } => report,
        };
        let full_report = validator.validate(&snap, &sg).unwrap();
        assert_eq!(
            inc_report.conforms, full_report.conforms,
            "step {step}: conforms drift"
        );
        assert_eq!(
            inc_report.has_violation, full_report.has_violation,
            "step {step}: has_violation drift"
        );
        let sig = |r: &rena_shacl::report::ValidationReport| -> BTreeSet<String> {
            r.results
                .iter()
                .map(|x| {
                    format!(
                        "{:?}|{:?}|{}|{:?}",
                        x.focus_node, x.source_shape, x.source_constraint_component.0, x.value
                    )
                })
                .collect()
        };
        assert_eq!(
            sig(&inc_report),
            sig(&full_report),
            "step {step}: results mismatch"
        );
    }
}

#[test]
fn t010_incremental_shacl_5k_entities_under_10ms() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let rdf_t = NamedNode::new(RDF_TYPE);
        let p_cls = iri("Person");
        let xsd_int = NamedNode::new("http://www.w3.org/2001/XMLSchema#integer");
        for i in 0..5000 {
            let s = iri(&format!("u{i}"));
            tx.insert(&Quad::triple(s.clone(), rdf_t.clone(), p_cls.clone()))
                .unwrap();
            tx.insert(&Quad::triple(
                s,
                nn("age"),
                Term::Literal(Literal {
                    lexical: "30".into(),
                    datatype: Some(xsd_int.clone()),
                    lang: None,
                    dir: None,
                }),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let shapes_ttl = format!(
        "@prefix : <{EX}> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n{SH_PRE}\
         :S a sh:NodeShape ; sh:targetClass :Person ;\n\
           sh:property [ sh:path :age ; sh:minCount 1 ; sh:datatype xsd:integer ] .\n"
    );
    let sg = ShapesGraph::from_quads(&common::parse_quads(&shapes_ttl)).unwrap();
    let validator = CoreValidator::new();
    let g = ds.default_graph().unwrap();
    let mut sess = IncrementalShaclSession::from_baseline(&g, &sg, &validator).unwrap();

    let delta = ShaclDelta {
        removed: vec![],
        inserted: vec![triple(
            iri("u1"),
            nn("age"),
            Term::Literal(Literal {
                lexical: "bad".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        )],
    };
    apply_mem_delta(&ds, &delta);
    let g2 = ds.default_graph().unwrap();
    let t0 = Instant::now();
    let out = sess.apply_delta(&g2, &sg, &validator, &delta).unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(matches!(out, IncrementalEvalOutcome::Incremental { .. }));
    assert!(
        elapsed_ms <= 10.0,
        "5k 实体图写后增量 SHACL 耗时 {elapsed_ms:.2}ms 超出 10 ms预算"
    );
}
