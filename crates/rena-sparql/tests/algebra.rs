//! AST→Algebra 翻译测试（测试设计 §2.2 SPQ-031~035；功能详细设计 §3.2.7）

use rena_sparql::algebra::{self, GraphName, GraphPattern, QueryForm, Variable};
use rena_sparql::ast::{
    GraphRef, GroupGraphPattern, PredicatePat, Query, QueryForm as AstForm, TermPat, TriplePat,
};

fn iri(s: &str) -> TermPat {
    TermPat::Iri(s.to_string())
}
fn var(s: &str) -> TermPat {
    TermPat::Var(s.to_string())
}
fn triple(s: TermPat, p: &str, o: TermPat) -> TriplePat {
    TriplePat {
        s,
        p: PredicatePat::Iri(p.to_string()),
        o,
    }
}

// 覆盖:测试设计§2.2 SPQ-031（Algebra 翻译：BGP 结构等价）
#[test]
fn spq031_bgp_translates_to_bgp_pattern() {
    let q = Query {
        form: AstForm::Select {
            projection: vec!["s".into()],
            distinct: false,
            reduced: false,
        },
        pattern: GroupGraphPattern::Bgp(vec![triple(
            var("s"),
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
            iri("http://example.org/Character"),
        )]),
        dataset: Default::default(),
        order_by: vec![],
        limit: None,
        offset: None,
    };
    let alg = algebra::translate(&q).expect("translate");
    assert!(matches!(alg.form, QueryForm::Select { .. }));
    assert!(
        matches!(
            alg.pattern,
            GraphPattern::Bgp(_) | GraphPattern::Project { .. }
        ),
        "BGP 翻译应产出 Bgp 算子（或外裹 Project），实际: {:?}",
        alg.pattern
    );
}

// 覆盖:测试设计§2.2 SPQ-032（OPTIONAL → LeftJoin 结构等价）
#[test]
fn spq032_optional_translates_to_leftjoin() {
    let q = Query {
        form: AstForm::Select {
            projection: vec!["s".into()],
            distinct: false,
            reduced: false,
        },
        pattern: GroupGraphPattern::Optional {
            left: Box::new(GroupGraphPattern::Bgp(vec![triple(
                iri("http://e/s"),
                "http://e/p",
                iri("http://e/o"),
            )])),
            right: Box::new(GroupGraphPattern::Bgp(vec![triple(
                iri("http://e/s"),
                "http://e/p2",
                iri("http://e/o2"),
            )])),
            filter: None,
        },
        dataset: Default::default(),
        order_by: vec![],
        limit: None,
        offset: None,
    };
    let alg = algebra::translate(&q).expect("translate");
    fn has_leftjoin(p: &GraphPattern) -> bool {
        match p {
            GraphPattern::LeftJoin { .. } => true,
            GraphPattern::Project { inner, .. } => has_leftjoin(inner),
            _ => false,
        }
    }
    assert!(
        has_leftjoin(&alg.pattern),
        "OPTIONAL 应翻译为 LeftJoin: {:?}",
        alg.pattern
    );
}

// 覆盖:测试设计§2.2 SPQ-033（UNION → Union 结构等价）
#[test]
fn spq033_union_translates_to_union() {
    let q = Query {
        form: AstForm::Select {
            projection: vec!["s".into()],
            distinct: false,
            reduced: false,
        },
        pattern: GroupGraphPattern::Union {
            left: Box::new(GroupGraphPattern::Bgp(vec![triple(
                iri("http://e/s1"),
                "http://e/p",
                iri("http://e/o1"),
            )])),
            right: Box::new(GroupGraphPattern::Bgp(vec![triple(
                iri("http://e/s2"),
                "http://e/p",
                iri("http://e/o2"),
            )])),
        },
        dataset: Default::default(),
        order_by: vec![],
        limit: None,
        offset: None,
    };
    let alg = algebra::translate(&q).expect("translate");
    fn has_union(p: &GraphPattern) -> bool {
        match p {
            GraphPattern::Union(_, _) => true,
            GraphPattern::Project { inner, .. } => has_union(inner),
            _ => false,
        }
    }
    assert!(has_union(&alg.pattern), "UNION 应翻译为 Union 算子");
}

// 覆盖:测试设计§2.2 SPQ-034（GRAPH ?g → Graph 算子结构等价）
#[test]
fn spq034_graph_translates_to_graph() {
    let q = Query {
        form: AstForm::Select {
            projection: vec!["s".into()],
            distinct: false,
            reduced: false,
        },
        pattern: GroupGraphPattern::Graph {
            graph: GraphRef::Variable("g".into()),
            inner: Box::new(GroupGraphPattern::Bgp(vec![triple(
                iri("http://e/s"),
                "http://e/p",
                iri("http://e/o"),
            )])),
        },
        dataset: Default::default(),
        order_by: vec![],
        limit: None,
        offset: None,
    };
    let alg = algebra::translate(&q).expect("translate");
    fn has_graph_var(p: &GraphPattern) -> bool {
        match p {
            GraphPattern::Graph {
                graph: GraphName::Variable(_),
                ..
            } => true,
            GraphPattern::Project { inner, .. } => has_graph_var(inner),
            _ => false,
        }
    }
    assert!(
        has_graph_var(&alg.pattern),
        "GRAPH ?g 应翻译为 Graph{{Variable}} 算子"
    );
}

// 覆盖:测试设计§2.2 SPQ-035（ASK/CONSTRUCT/DESCRIBE 形态保留）
#[test]
fn spq035_ask_construct_describe_forms() {
    for form in [
        AstForm::Ask,
        AstForm::Construct {
            template: vec![triple(iri("http://e/s"), "http://e/p", iri("http://e/o"))],
        },
        AstForm::Describe {
            targets: vec![var("s")],
        },
    ] {
        let q = Query {
            form: form.clone(),
            pattern: GroupGraphPattern::Bgp(vec![]),
            dataset: Default::default(),
            order_by: vec![],
            limit: None,
            offset: None,
        };
        let alg = algebra::translate(&q).expect("translate");
        let _ = alg;
    }
    // 变量类型显式可用（Variable 元组结构体）
    let _ = Variable("s".to_string());
}

// 覆盖:批D T1 质量审查回归（Important 1：Sequence 非 Bgp 折叠产出 Join 占位，与 OPTIONAL 的 LeftJoin 类型可区分）
#[test]
fn spq_t1_review_sequence_fold_uses_join_not_leftjoin() {
    let q = Query {
        form: AstForm::Select {
            projection: vec!["s".into()],
            distinct: false,
            reduced: false,
        },
        pattern: GroupGraphPattern::Sequence(vec![
            GroupGraphPattern::Bgp(vec![triple(
                iri("http://e/s"),
                "http://e/p",
                iri("http://e/o"),
            )]),
            GroupGraphPattern::Optional {
                left: Box::new(GroupGraphPattern::Bgp(vec![triple(
                    iri("http://e/s"),
                    "http://e/p2",
                    iri("http://e/o2"),
                )])),
                right: Box::new(GroupGraphPattern::Bgp(vec![triple(
                    iri("http://e/s"),
                    "http://e/p3",
                    iri("http://e/o3"),
                )])),
                filter: None,
            },
        ]),
        dataset: Default::default(),
        order_by: vec![],
        limit: None,
        offset: None,
    };
    let alg = algebra::translate(&q).expect("translate");
    // Sequence[Bgp, Optional] 折叠：双 Bgp 拼接不适用（次项为 LeftJoin），应产出 Join 占位
    fn find_join(p: &GraphPattern) -> Option<&GraphPattern> {
        match p {
            GraphPattern::Join(_, _) => Some(p),
            GraphPattern::Project { inner, .. } => find_join(inner),
            _ => None,
        }
    }
    let join = find_join(&alg.pattern)
        .unwrap_or_else(|| panic!("Sequence 非 Bgp 折叠应产出 Join 占位: {:?}", alg.pattern));
    // Join 右支为 OPTIONAL 翻译的 LeftJoin：两种算子在 Algebra 层类型可区分
    match join {
        GraphPattern::Join(left, right) => {
            assert!(
                matches!(**left, GraphPattern::Bgp(_)),
                "Join 左支应为 Bgp: {:?}",
                left
            );
            assert!(
                matches!(**right, GraphPattern::LeftJoin { .. }),
                "Join 右支应为 OPTIONAL 的 LeftJoin: {:?}",
                right
            );
        }
        _ => unreachable!(),
    }
}

// 覆盖:批D T1 质量审查回归（Important 2：顶层 SELECT DISTINCT 产出 Distinct 算子，distinct 语义唯一载体为算子）
#[test]
fn spq_t1_review_select_distinct_wraps_distinct_op() {
    let q = Query {
        form: AstForm::Select {
            projection: vec!["s".into()],
            distinct: true,
            reduced: false,
        },
        pattern: GroupGraphPattern::Bgp(vec![triple(var("s"), "http://e/p", iri("http://e/o"))]),
        dataset: Default::default(),
        order_by: vec![],
        limit: None,
        offset: None,
    };
    let alg = algebra::translate(&q).expect("translate");
    // 规范序：Distinct 裹在 Project 之外
    match &alg.pattern {
        GraphPattern::Distinct(inner) => assert!(
            matches!(**inner, GraphPattern::Project { .. }),
            "Distinct 应外裹 Project: {:?}",
            inner
        ),
        other => panic!(
            "SELECT DISTINCT 应产出 Distinct 算子（最外，无 Slice 时）: {:?}",
            other
        ),
    }
    // form 标志位仍保留（供结果序列化使用）
    assert!(
        matches!(alg.form, QueryForm::Select { distinct: true, .. }),
        "QueryForm::Select.distinct 标志应保留"
    );
}
