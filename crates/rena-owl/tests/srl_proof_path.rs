//! Issue #95 SRL ProofPath 与只读 ReasonerSession 推导重建单元测试

use rena_owl::engine::MaterializeLimits;
use rena_owl::error::ReasonerError;
use rena_owl::materialization::{MaterializeMode, ReasonerSession};
use rena_owl::srl::{
    build_proof_path, check_wellformed, eval_ruleset, eval_ruleset_with_proofs, parse_ruleset,
    stratify_ruleset, SrlDerivationRecord, SrlFnEvaluator, SrlGraph, SrlProofLimits, SrlProofNode,
    SrlTriple,
};
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{HashMap, HashSet};

const EX: &str = "http://ex.org/";

struct SparqlBridge(rena_storage::memory::MemoryGraph);

impl SparqlBridge {
    fn new() -> Self {
        Self(
            MemoryDataset::new(1)
                .default_graph()
                .expect("default_graph"),
        )
    }
}

impl SrlFnEvaluator for SparqlBridge {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        rena_sparql::exec::eval_srl_fn(&self.0, name, args)
            .map_err(|e| ReasonerError::Unsupported(format!("委托静态错: {e}")))
    }
}

struct EcMockBridge {
    inner: SparqlBridge,
}

impl SrlFnEvaluator for EcMockBridge {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        if name == rena_owl::ec::vocab::FN_HOLDS_AT {
            return Ok(Some(Term::Literal(Literal {
                lexical: "true".to_string(),
                datatype: Some(NamedNode::new(rena_owl::ec::vocab::XSD_BOOLEAN)),
                lang: None,
                dir: None,
            })));
        }
        self.inner.eval_fn(name, args)
    }
}

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn iri(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn graph_of(ttl: &str) -> SrlGraph {
    let mut g = SrlGraph::default();
    for q in TurtleStarParser.parse(ttl.as_bytes()) {
        let q = q.expect("parse");
        g.insert((q.s, q.p, q.o));
    }
    g
}

#[test]
fn srl_proof_path_captures_multi_hop_not_filter_and_ec_temporal_guards() {
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        PREFIX fn: <https://rena.dev/fn#>
        RULE {{ ?x ex:reachable ?y }} WHERE {{ ?x ex:edge ?y }}
        RULE {{ ?x ex:reachable ?z }} WHERE {{ ?x ex:reachable ?y . ?y ex:edge ?z }}
        RULE {{ ?x ex:activeTarget ?z }} WHERE {{
            ?x ex:reachable ?z .
            ?z ex:score ?sc .
            FILTER(?sc >= 10)
            FILTER(fn:holdsAt(?x, ex:edge, ?z, 5))
            NOT {{ ?z ex:blocked true }}
        }}
        "#
    );
    let base = graph_of(&format!(
        r#"
        @prefix ex: <{EX}> .
        ex:a ex:edge ex:b .
        ex:b ex:edge ex:c .
        ex:c ex:score 12 .
        "#
    ));
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let bridge = EcMockBridge {
        inner: SparqlBridge::new(),
    };
    let limits = MaterializeLimits::default();

    let plain = eval_ruleset(&rs, &strata, &base, &bridge, &limits).unwrap();
    let traced = eval_ruleset_with_proofs(
        &rs,
        &strata,
        &base,
        &bridge,
        &limits,
        &SrlProofLimits::default(),
    )
    .unwrap();

    // 与原求值器派生集严格逐字一致
    let plain_set: HashSet<SrlTriple> = plain.iter().cloned().collect();
    let traced_set: HashSet<SrlTriple> = traced.derived.iter().cloned().collect();
    assert_eq!(plain_set, traced_set);
    assert!(!traced.proof_truncated);

    let goal: SrlTriple = (iri("a"), nn("activeTarget"), iri("c"));
    assert!(traced.derived.contains(&goal));
    let proof = build_proof_path(&goal, &base, &traced.derivations, 32);
    match proof {
        SrlProofNode::Derived {
            triple,
            rule_index,
            premises,
            negative_guards,
            filter_guards,
            bindings,
            ..
        } => {
            assert_eq!(triple, goal);
            assert_eq!(rule_index, Some(2));
            assert!(bindings.iter().any(|(k, v)| k == "x" && *v == iri("a")));
            assert!(bindings.iter().any(|(k, v)| k == "z" && *v == iri("c")));
            assert_eq!(negative_guards.len(), 1);
            assert!(!negative_guards[0].ground_only);
            assert!(filter_guards
                .iter()
                .any(|g| g.kind == "filter" && g.satisfied));
            assert!(filter_guards
                .iter()
                .any(|g| g.kind == "ec_temporal" && g.satisfied));
            assert_eq!(premises.len(), 2);
            // 其中一条前提 `?x ex:reachable ?z` 本身也是多跳派生
            let reachable_node = premises
                .iter()
                .find(|p| matches!(p, SrlProofNode::Derived { .. }))
                .expect("reachable 前提应展开为 Derived 子树");
            match reachable_node {
                SrlProofNode::Derived {
                    premises: hop_premises,
                    ..
                } => {
                    assert!(hop_premises.len() == 2);
                }
                _ => unreachable!(),
            }
        }
        other => panic!("期望 Derived 证明节点，实得: {other:?}"),
    }
}

#[test]
fn srl_proof_limits_truncate_steps_depth_and_break_cycles() {
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ?s ex:p1 ?o }} WHERE {{ ?s ex:in ?o }}
        RULE {{ ?s ex:p2 ?o }} WHERE {{ ?s ex:p1 ?o }}
        RULE {{ ?s ex:p3 ?o }} WHERE {{ ?s ex:p2 ?o }}
        "#
    );
    let base = graph_of(&format!(
        "@prefix ex: <{EX}> . ex:a ex:in ex:b . ex:c ex:in ex:d ."
    ));
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let bridge = SparqlBridge::new();

    // 步数上限触发 proof_truncated=true，但派生三元组全部保留
    let res = eval_ruleset_with_proofs(
        &rs,
        &strata,
        &base,
        &bridge,
        &MaterializeLimits::default(),
        &SrlProofLimits {
            max_proof_steps: 2,
            max_proof_depth: 32,
        },
    )
    .unwrap();
    assert_eq!(res.derived.len(), 6);
    assert!(res.proof_truncated);
    assert_eq!(res.derivations.len(), 2);

    // 深度上限触发 DepthTruncated
    let full = eval_ruleset_with_proofs(
        &rs,
        &strata,
        &base,
        &bridge,
        &MaterializeLimits::default(),
        &SrlProofLimits::default(),
    )
    .unwrap();
    let leaf: SrlTriple = (iri("a"), nn("p3"), iri("b"));
    let shallow = build_proof_path(&leaf, &base, &full.derivations, 1);
    match shallow {
        SrlProofNode::Derived { premises, .. } => {
            assert!(matches!(premises[0], SrlProofNode::DepthTruncated { .. }));
        }
        other => panic!("期望根 Derived + DepthTruncated 子节点，实得: {other:?}"),
    }

    // 手工构造环状推导记录：build_proof_path 必须安全收敛到 CycleRef
    let t1: SrlTriple = (iri("x"), nn("q"), iri("y"));
    let t2: SrlTriple = (iri("y"), nn("q"), iri("x"));
    let mut cyc = HashMap::new();
    cyc.insert(
        t1.clone(),
        SrlDerivationRecord {
            conclusion: t1.clone(),
            rule_index: Some(0),
            rule_id: None,
            stratum: 0,
            round: 1,
            is_data_block: false,
            bindings: Vec::new(),
            positive_premises: vec![t2.clone()],
            negative_guards: Vec::new(),
            filter_guards: Vec::new(),
        },
    );
    cyc.insert(
        t2.clone(),
        SrlDerivationRecord {
            conclusion: t2.clone(),
            rule_index: Some(0),
            rule_id: None,
            stratum: 0,
            round: 1,
            is_data_block: false,
            bindings: Vec::new(),
            positive_premises: vec![t1.clone()],
            negative_guards: Vec::new(),
            filter_guards: Vec::new(),
        },
    );
    let cyc_tree = build_proof_path(&t1, &SrlGraph::default(), &cyc, 32);
    match cyc_tree {
        SrlProofNode::Derived { premises, .. } => match &premises[0] {
            SrlProofNode::Derived {
                premises: inner, ..
            } => {
                assert!(matches!(inner[0], SrlProofNode::CycleRef { .. }));
            }
            other => panic!("期望内层 Derived，实得: {other:?}"),
        },
        other => panic!("期望外层 Derived，实得: {other:?}"),
    }
}

#[test]
fn reasoner_session_rebuild_derivations_readonly_preserves_committed_version() {
    let ds = MemoryDataset::new(1);
    let rdfs_sc = NamedNode::new("http://www.w3.org/2000/01/rdf-schema#subClassOf");
    let rdf_type = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");

    // 1. 写入断言并通过 Eager 物化提交
    let mut tx = ds.begin_write().unwrap();
    let q1 = Quad::triple(iri("A"), rdfs_sc.clone(), iri("B"));
    let q2 = Quad::triple(iri("x"), rdf_type.clone(), iri("A"));
    tx.insert(&q1).unwrap();
    tx.insert(&q2).unwrap();
    let mut writer_session =
        ReasonerSession::new_rdfs(&ds, MaterializeMode::Eager, MaterializeLimits::default())
            .unwrap();
    writer_session.on_write(&mut *tx, &[], &[q1, q2]).unwrap();
    tx.commit().unwrap();
    let saved_state = writer_session.export_derived_state();
    let ver_after_write = ds.committed_version();

    // 2. 新建请求作用域 session（仅恢复 DerivedState，缺 derivations 表），走只读重建
    let mut reader_session =
        ReasonerSession::new_rdfs(&ds, MaterializeMode::Eager, MaterializeLimits::default())
            .unwrap();
    reader_session.restore_derived_state(saved_state).unwrap();
    let goal = Quad::triple(iri("x"), rdf_type, iri("B"));
    assert!(matches!(
        reader_session.explain(&goal),
        Err(ReasonerError::NotDerived(ref m)) if m.contains("记录缺失")
    ));

    reader_session.rebuild_derivations_readonly().unwrap();
    let proof = reader_session.explain(&goal).expect("只读重建后应可解释");
    assert_eq!(proof.conclusion, goal);
    // 验证零 WriteTx 提交：committed_version 完全不变
    assert_eq!(ds.committed_version(), ver_after_write);
}

#[test]
fn srl_proof_path_captures_not_ground_where_ground_and_group() {
    let xsd_int = "http://www.w3.org/2001/XMLSchema#integer";
    let int_lit = |n: i64| {
        Term::Literal(rena_rdf::term::Literal {
            lexical: n.to_string(),
            datatype: Some(NamedNode::new(xsd_int)),
            lang: None,
            dir: None,
        })
    };
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ex:d ex:seed true }} WHERE {{ }}
        RULE {{ ?x ex:groundSeen ?x }} WHERE GROUND {{
            ?x ex:seed true .
            NOT GROUND {{ ?x ex:blocked true }}
        }}
        RULE {{ ?g ex:total ?s }} WHERE {{
            GROUP BY ?g {{
                ?item ex:group ?g .
                ?item ex:val ?v .
                FILTER(?v > 0)
            }} [ ?s := SUM(?v) ]
        }}
        "#
    );
    let base = graph_of(&format!(
        r#"
        @prefix ex: <{EX}> .
        ex:a ex:seed true .
        ex:i1 ex:group ex:g1 ; ex:val 3 .
        ex:i2 ex:group ex:g1 ; ex:val 4 .
        "#
    ));
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let traced = eval_ruleset_with_proofs(
        &rs,
        &strata,
        &base,
        &SparqlBridge::new(),
        &MaterializeLimits::default(),
        &SrlProofLimits::default(),
    )
    .unwrap();

    // WHERE GROUND 仅匹配 base（ex:a），不匹配 Rule0 派生的 ex:d
    let ground_goal: SrlTriple = (iri("a"), nn("groundSeen"), iri("a"));
    let derived_skip: SrlTriple = (iri("d"), nn("groundSeen"), iri("d"));
    assert!(traced.derived.contains(&ground_goal));
    assert!(!traced.derived.contains(&derived_skip));

    match build_proof_path(&ground_goal, &base, &traced.derivations, 16) {
        SrlProofNode::Derived {
            negative_guards,
            premises,
            ..
        } => {
            assert_eq!(negative_guards.len(), 1);
            assert!(negative_guards[0].ground_only);
            assert!(negative_guards[0].description.starts_with("NOT GROUND "));
            assert_eq!(premises.len(), 1);
        }
        other => panic!("期望 Derived，实得: {other:?}"),
    }

    let group_goal: SrlTriple = (iri("g1"), nn("total"), int_lit(7));
    assert!(traced.derived.contains(&group_goal));
    match build_proof_path(&group_goal, &base, &traced.derivations, 16) {
        SrlProofNode::Derived {
            premises,
            filter_guards,
            bindings,
            ..
        } => {
            assert_eq!(premises.len(), 4);
            assert!(filter_guards
                .iter()
                .any(|g| g.kind == "group" && g.satisfied && g.expression.contains("SUM(?v)")));
            assert!(bindings.iter().any(|(k, v)| k == "s" && *v == int_lit(7)));
        }
        other => panic!("期望 Derived，实得: {other:?}"),
    }
}

#[test]
fn srl_i152_compact_proof_store_matches_repeated_assign_group_and_limits() {
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ?x ex:res ?y2 }} WHERE {{
            ?x ex:raw ?v .
            FILTER(?v > 1)
            SET(?v1 := ?v + 10) .
            SET(?y2 := ?v1 * 2) .
            FILTER(?y2 > 20)
        }}
        RULE {{ ?g ex:sum ?total }} WHERE {{
            GROUP BY ?g {{
                ?i ex:g ?g .
                ?i ex:n ?n .
                FILTER(?n >= 2)
            }} [ ?total := SUM(?n) ]
        }}
        "#
    );
    let base = graph_of(&format!(
        r#"
        @prefix ex: <{EX}> .
        ex:a ex:raw 3 .
        ex:i1 ex:g ex:g1 ; ex:n 2 .
        ex:i2 ex:g ex:g1 ; ex:n 5 .
        "#
    ));
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let limits = MaterializeLimits::default();
    let plimits = SrlProofLimits {
        max_proof_steps: 100,
        max_proof_depth: 8,
    };
    let res =
        eval_ruleset_with_proofs(&rs, &strata, &base, &SparqlBridge::new(), &limits, &plimits)
            .unwrap();
    let int_dt = NamedNode::new("http://www.w3.org/2001/XMLSchema#integer");
    let lit_26 = Term::Literal(Literal {
        lexical: "26".into(),
        datatype: Some(int_dt.clone()),
        lang: None,
        dir: None,
    });
    let goal1: SrlTriple = (iri("a"), nn("res"), lit_26);
    assert!(res.derived.contains(&goal1));
    match build_proof_path(&goal1, &base, &res.derivations, plimits.max_proof_depth) {
        SrlProofNode::Derived {
            filter_guards,
            bindings,
            ..
        } => {
            assert_eq!(filter_guards.len(), 2);
            assert!(
                filter_guards[0].expression.contains("\"3\""),
                "first FILTER must capture ?v=3, got {:?}",
                filter_guards[0].expression
            );
            assert!(
                filter_guards[1].expression.contains("\"26\""),
                "second FILTER must capture ?y2=26, got {:?}",
                filter_guards[1].expression
            );
            assert!(bindings.iter().any(|(k, _)| k == "v1"));
        }
        other => panic!("expected Derived, got {other:?}"),
    }
    let goal2: SrlTriple = (
        iri("g1"),
        nn("sum"),
        Term::Literal(Literal {
            lexical: "7".into(),
            datatype: Some(int_dt),
            lang: None,
            dir: None,
        }),
    );
    match build_proof_path(&goal2, &base, &res.derivations, plimits.max_proof_depth) {
        SrlProofNode::Derived {
            filter_guards,
            premises,
            ..
        } => {
            assert_eq!(premises.len(), 4);
            assert!(filter_guards
                .iter()
                .any(|g| g.kind == "group" && g.satisfied));
            assert!(filter_guards
                .iter()
                .any(|g| g.kind == "filter" && g.satisfied && g.expression.contains("\"2\"")));
            assert!(filter_guards
                .iter()
                .any(|g| g.kind == "filter" && g.satisfied && g.expression.contains("\"5\"")));
        }
        other => panic!("expected group Derived, got {other:?}"),
    }
}
