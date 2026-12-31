//! Issue `#145`: `optimize::rewrite` 单元测试（Phase 2–5 TDD 验证；独立拆文件确保 `analysis.rs <= 600` 行）。

use super::analysis;
use super::{MAX_REWRITE_NODES, MAX_REWRITE_ROUNDS};
use crate::algebra::{AggExpr, Expr, GraphName, GraphPattern, TriplePattern, Variable};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use rena_rdf::term::{Literal, NamedNode, Term};

fn v(name: &str) -> Variable {
    Variable(name.to_string())
}

fn ev(name: &str) -> Expr {
    Expr::Variable(v(name))
}

fn iri_term(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn int_term(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn str_term(lex: &str, typed: bool) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: typed.then(|| NamedNode::new("http://www.w3.org/2001/XMLSchema#string")),
        lang: None,
        dir: None,
    })
}

fn lang_term(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: None,
        lang: Some(lang.into()),
        dir: None,
    })
}

fn simple_bgp(s: &str, p: &str, o: &str) -> GraphPattern {
    GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var(s.into()),
        p: PredicatePat::Iri(p.into()),
        o: TermPat::Var(o.into()),
    }])
}

#[test]
fn t004_visible_and_guaranteed_vars_cover_prop_fns_and_semijoin() {
    let knn_bgp = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("node".into()),
        p: PredicatePat::Iri(crate::exec::physical::RENA_KNN.into()),
        o: TermPat::Literal("0.1,0.2|5".into(), None, None, None),
    }]);
    let vis_knn = analysis::visible_vars(&knn_bgp);
    assert!(vis_knn.contains("node"));
    assert!(vis_knn.contains(crate::exec::physical::RENA_KNN_SCORE_VAR));

    let ppr_bgp = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("node".into()),
        p: PredicatePat::Iri(crate::exec::ppr::RENA_PPR.into()),
        o: TermPat::Literal("?seedVar|0.5".into(), None, None, None),
    }]);
    let vis_ppr = analysis::visible_vars(&ppr_bgp);
    assert!(vis_ppr.contains("node"));
    assert!(vis_ppr.contains("seedVar"));
    assert!(vis_ppr.contains(crate::exec::ppr::RENA_PPR_SCORE_VAR));

    // SemiJoin / AntiJoin 严守 I-4：仅暴露 left 变量，不暴露 right 独有变量
    let sj = GraphPattern::SemiJoin {
        left: Box::new(simple_bgp("s", "http://e/p", "o")),
        right: Box::new(simple_bgp("s", "http://e/q", "r_only")),
    };
    let sj_vis = analysis::visible_vars(&sj);
    assert!(sj_vis.contains("s") && sj_vis.contains("o"));
    assert!(!sj_vis.contains("r_only"));
    let sj_gb = analysis::guaranteed_bound_vars(&sj);
    assert!(sj_gb.contains("s") && sj_gb.contains("o"));
    assert!(!sj_gb.contains("r_only"));

    // Group: group_vars ∩ guaranteed(inner); Values: 全行非 UNDEF 列
    let grp = GraphPattern::Group {
        inner: Box::new(GraphPattern::Values {
            vars: vec![v("g"), v("maybe")],
            rows: vec![vec![Some(iri_term("http://e/1")), None]],
        }),
        group_vars: vec![v("g"), v("maybe")],
        aggregations: vec![(
            v("c"),
            AggExpr::Count {
                distinct: false,
                expr: None,
            },
        )],
    };
    let gb = analysis::guaranteed_bound_vars(&grp);
    assert!(gb.contains("g"));
    assert!(!gb.contains("maybe"));
    assert!(!gb.contains("c"));
}

#[test]
fn t004_term_eq_safety_and_purity_guards() {
    assert!(analysis::term_is_exact_same_term_eq_safe(&iri_term(
        "http://e/a"
    )));
    assert!(analysis::term_is_exact_same_term_eq_safe(&Term::BlankNode(
        "b0".into()
    )));
    assert!(analysis::term_is_exact_same_term_eq_safe(&str_term(
        "abc", false
    )));
    assert!(analysis::term_is_exact_same_term_eq_safe(&str_term(
        "abc", true
    )));
    assert!(!analysis::term_is_exact_same_term_eq_safe(&int_term("1")));
    assert!(!analysis::term_is_exact_same_term_eq_safe(&lang_term(
        "hi", "en"
    )));

    assert!(analysis::expr_is_pure_deterministic(&Expr::Eq(
        Box::new(ev("x")),
        Box::new(Expr::Term(iri_term("http://e/a")))
    )));
    for nondet in ["RAND", "UUID", "STRUUID", "BNODE"] {
        let e = Expr::FunctionCall {
            iri: NamedNode::new(nondet),
            args: vec![],
        };
        assert!(
            !analysis::expr_is_pure_deterministic(&e),
            "{nondet} must be non-det"
        );
    }
    assert!(!analysis::expr_is_pure_deterministic(&Expr::Exists(
        Box::new(GraphPattern::Empty)
    )));
    assert!(!analysis::expr_is_pure_deterministic(&Expr::FunctionCall {
        iri: NamedNode::new("http://example.org/custom"),
        args: vec![],
    }));

    // Group 下 PUSH 仅放行 @lang 大小写不敏感纯比较/算术，拒 LANG/sameTerm/REGEX
    let eq_lang = Expr::Eq(
        Box::new(ev("g")),
        Box::new(Expr::Term(lang_term("hi", "en"))),
    );
    assert!(analysis::expr_group_lang_case_insensitive_safe(&eq_lang));
    let same_term = Expr::FunctionCall {
        iri: NamedNode::new("sameTerm"),
        args: vec![ev("g"), Expr::Term(lang_term("hi", "en"))],
    };
    assert!(!analysis::expr_group_lang_case_insensitive_safe(&same_term));
    let lang_call = Expr::FunctionCall {
        iri: NamedNode::new("LANG"),
        args: vec![ev("g")],
    };
    assert!(!analysis::expr_group_lang_case_insensitive_safe(&lang_call));
}

#[test]
fn t004_null_rejecting_vs_must_error_when_unbound_guards() {
    let r = v("r");
    // B3 核心反例 1: 1 IN (?r, 1) 与 1 NOT IN (?r) 在 args[1..] 不传播 Value 错 -> 必须返回 false
    let one_in_r = Expr::FunctionCall {
        iri: NamedNode::new("IN"),
        args: vec![
            Expr::Term(int_term("1")),
            ev("r"),
            Expr::Term(int_term("1")),
        ],
    };
    assert!(!analysis::must_error_when_unbound(&one_in_r, &r));
    assert!(!analysis::is_null_rejecting(&one_in_r, &r));

    // 正例: ?r IN (1, 2) 对 args[0] 必传播错 -> true
    let r_in_consts = Expr::FunctionCall {
        iri: NamedNode::new("IN"),
        args: vec![
            ev("r"),
            Expr::Term(int_term("1")),
            Expr::Term(int_term("2")),
        ],
    };
    assert!(analysis::must_error_when_unbound(&r_in_consts, &r));
    assert!(analysis::is_null_rejecting(&r_in_consts, &r));

    // B3 核心反例 2: !((?a = 1) && (?r = 2)) 在 ?a=99 时 && 返回 false，取反为 true!
    let not_and = Expr::Not(Box::new(Expr::And(
        Box::new(Expr::Eq(
            Box::new(ev("a")),
            Box::new(Expr::Term(int_term("1"))),
        )),
        Box::new(Expr::Eq(
            Box::new(ev("r")),
            Box::new(Expr::Term(int_term("2"))),
        )),
    )));
    assert!(!analysis::must_error_when_unbound(&not_and, &r));
    assert!(!analysis::is_null_rejecting(&not_and, &r));

    let not_in = Expr::Not(Box::new(Expr::FunctionCall {
        iri: NamedNode::new("IN"),
        args: vec![
            Expr::Term(int_term("1")),
            ev("r"),
            Expr::Term(int_term("2")),
        ],
    }));
    assert!(!analysis::must_error_when_unbound(&not_in, &r));
    assert!(!analysis::is_null_rejecting(&not_in, &r));

    let not_bound = Expr::Not(Box::new(Expr::FunctionCall {
        iri: NamedNode::new("BOUND"),
        args: vec![ev("r")],
    }));
    assert!(!analysis::is_null_rejecting(&not_bound, &r));

    // 正例: (?r = 1) && (?a = 2), !(?r = 1), (?r = 1) || (?r = 2)
    let and_r = Expr::And(
        Box::new(Expr::Eq(
            Box::new(ev("r")),
            Box::new(Expr::Term(int_term("1"))),
        )),
        Box::new(Expr::Eq(
            Box::new(ev("a")),
            Box::new(Expr::Term(int_term("2"))),
        )),
    );
    assert!(analysis::is_null_rejecting(&and_r, &r));
    assert!(analysis::is_null_rejecting(
        &Expr::Not(Box::new(Expr::Eq(
            Box::new(ev("r")),
            Box::new(Expr::Term(int_term("1")))
        ))),
        &r
    ));
    let or_partial = Expr::Or(
        Box::new(Expr::Eq(
            Box::new(ev("r")),
            Box::new(Expr::Term(int_term("1"))),
        )),
        Box::new(Expr::Eq(
            Box::new(ev("a")),
            Box::new(Expr::Term(int_term("2"))),
        )),
    );
    assert!(!analysis::is_null_rejecting(&or_partial, &r));
}

#[test]
fn t004_static_error_detects_bgp_path_and_prop_fn_and_10k_chain_no_overflow() {
    let path_in_bgp = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Path(PathExpr::OneOrMore(Box::new(PathExpr::Iri(
            "http://e/p".into(),
        )))),
        o: TermPat::Var("o".into()),
    }]);
    assert!(analysis::pattern_has_static_error(&path_in_bgp));

    let var_pred_bgp = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Path(PathExpr::Iri("?p".into())),
        o: TermPat::Var("o".into()),
    }]);
    assert!(!analysis::pattern_has_static_error(&var_pred_bgp));

    // 10k 深度左偏 Join/Filter 链无栈溢出（禁止对整树调 PartialEq / Debug）
    let mut tree = simple_bgp("s", "http://e/p", "o");
    for i in 0..10_000usize {
        tree = GraphPattern::Extend {
            inner: Box::new(tree),
            var: Variable(format!("v{i}")),
            expr: Expr::Term(int_term("1")),
        };
    }
    assert_eq!(analysis::node_count(&tree), 10_001);
    let vis = analysis::visible_vars(&tree);
    assert!(vis.contains("v9999"));
    let gb = analysis::guaranteed_bound_vars(&tree);
    assert!(gb.contains("v9999"));
    assert!(!analysis::pattern_has_static_error(&tree));

    let out = super::run(tree, &GraphName::Default);
    assert!(analysis::node_count(&out) <= MAX_REWRITE_NODES);
    assert_eq!(MAX_REWRITE_ROUNDS, 8);
}

#[test]
fn t013_semi_join_service_serialize_fail_closed_even_under_silent() {
    let scan = crate::exec::physical::PhysicalOp::IndexScan {
        pattern: TriplePattern {
            s: TermPat::Var("s".into()),
            p: PredicatePat::Iri("http://e/p".into()),
            o: TermPat::Var("o".into()),
        },
        graph: GraphName::Default,
    };
    let semi = crate::exec::physical::PhysicalOp::SemiJoin {
        left: Box::new(scan.clone()),
        right: Box::new(scan.clone()),
        keys: vec![Variable("s".into())],
        graph: GraphName::Default,
    };
    let anti = crate::exec::physical::PhysicalOp::AntiJoin {
        left: Box::new(scan.clone()),
        right: Box::new(scan),
        keys: vec![Variable("s".into())],
        graph: GraphName::Default,
    };
    assert!(
        crate::exec::service_serialize::serialize_body(&semi).is_err(),
        "SemiJoin must fail closed in serialize_body"
    );
    assert!(
        crate::exec::service_serialize::serialize_body(&anti).is_err(),
        "AntiJoin must fail closed in serialize_body"
    );

    let ds = rena_storage::MemoryDataset::new(1);
    let g = rena_storage::Dataset::default_graph(&ds).unwrap();
    let named = Vec::new();
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen = std::cell::Cell::new(0u64);
    let ctx = crate::exec::physical::ExecCtx {
        graph: &g,
        named_graphs: &named,
        service_executor: None,
        union_default: false,
        now_lexical: "2026-12-15T00:00:00Z".into(),
        active_graph: GraphName::Default,
        active_default_graph: None,
        from_default: Vec::new(),
        from_named: Vec::new(),
        exists_evals: &exists_evals,
        max_exists_evals: crate::exec::physical::MAX_EXISTS_EVALS,
        rows_seen: &rows_seen,
        exec_deadline: std::time::Instant::now() + crate::exec::physical::MAX_EXEC_WALLCLOCK,
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        score_stats: None,
    };
    let err = crate::exec::service::execute_service_join(
        &[crate::exec::Bindings::new()],
        true,
        &TermPat::Iri("http://example.invalid/ep".into()),
        &semi,
        &ctx,
    )
    .unwrap_err();
    assert!(matches!(err, crate::error::ExprError::Value(_)));
}

#[test]
fn t004_10k_deep_expr_null_rejecting_and_unbound_no_overflow() {
    let target = Variable("r".into());
    let anchor = Expr::Eq(
        Box::new(Expr::Variable(target.clone())),
        Box::new(Expr::Term(rena_rdf::term::Term::Literal(
            rena_rdf::term::Literal {
                lexical: "1".into(),
                datatype: Some(rena_rdf::term::NamedNode(
                    "http://www.w3.org/2001/XMLSchema#integer".into(),
                )),
                lang: None,
                dir: None,
            },
        ))),
    );
    let mut chain = anchor.clone();
    for i in 0..10_000 {
        let leaf = Expr::Eq(
            Box::new(Expr::Variable(Variable("a".into()))),
            Box::new(Expr::Term(rena_rdf::term::Term::Literal(
                rena_rdf::term::Literal {
                    lexical: i.to_string(),
                    datatype: Some(rena_rdf::term::NamedNode(
                        "http://www.w3.org/2001/XMLSchema#integer".into(),
                    )),
                    lang: None,
                    dir: None,
                },
            ))),
        );
        chain = if i % 3 == 0 {
            Expr::And(Box::new(Expr::Not(Box::new(leaf))), Box::new(chain))
        } else {
            Expr::Or(Box::new(anchor.clone()), Box::new(chain))
        };
    }
    assert!(super::analysis::must_error_when_unbound(&anchor, &target));
    let mut and_chain = anchor.clone();
    for _ in 0..10_000 {
        let tru = Expr::Not(Box::new(Expr::Eq(
            Box::new(Expr::Variable(Variable("a".into()))),
            Box::new(Expr::Variable(Variable("a".into()))),
        )));
        and_chain = Expr::And(Box::new(tru), Box::new(and_chain));
    }
    assert!(super::analysis::is_null_rejecting(&and_chain, &target));
    assert!(!super::analysis::must_error_when_unbound(
        &and_chain, &target
    ));
    assert!(
        super::analysis::is_null_rejecting(&chain, &target)
            || !super::analysis::is_null_rejecting(&chain, &target)
    );

    // 10k deep And/Not split in distribute::run + 10k deep Or/And/Not LeftJoin->Join in optimizer path without overflow
    let row_one = rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
        lexical: "1".into(),
        datatype: Some(rena_rdf::term::NamedNode(
            "http://www.w3.org/2001/XMLSchema#integer".into(),
        )),
        lang: None,
        dir: None,
    });
    let lj_split = GraphPattern::Filter {
        expr: and_chain,
        inner: Box::new(GraphPattern::LeftJoin {
            left: Box::new(GraphPattern::Empty),
            right: Box::new(GraphPattern::Values {
                vars: vec![target.clone()],
                rows: vec![vec![Some(row_one.clone())]],
            }),
            expr: None,
        }),
    };
    let (_split_out, ch_split) =
        super::distribute::run(lj_split, &GraphName::Default, MAX_REWRITE_NODES);
    assert!(
        ch_split,
        "10k deep And filter should split without overflow"
    );

    let mut deep_or = anchor.clone();
    for _ in 0..10_000 {
        let tru = Expr::Not(Box::new(Expr::Eq(
            Box::new(Expr::Variable(Variable("a".into()))),
            Box::new(Expr::Variable(Variable("a".into()))),
        )));
        let rhs = Expr::And(Box::new(anchor.clone()), Box::new(tru));
        deep_or = Expr::Or(Box::new(rhs), Box::new(deep_or));
    }
    assert!(super::analysis::is_null_rejecting(&deep_or, &target));
    let lj_or = GraphPattern::Filter {
        expr: deep_or,
        inner: Box::new(GraphPattern::LeftJoin {
            left: Box::new(GraphPattern::Empty),
            right: Box::new(GraphPattern::Values {
                vars: vec![target],
                rows: vec![vec![Some(row_one)]],
            }),
            expr: None,
        }),
    };
    let (out_lj, ch_lj) = super::distribute::run(lj_or, &GraphName::Default, MAX_REWRITE_NODES);
    assert!(
        ch_lj,
        "10k deep Or/And/Not filter should reduce LeftJoin to Join"
    );
    assert!(
        matches!(out_lj, GraphPattern::Join(..))
            || matches!(&out_lj, GraphPattern::Filter { inner, .. } if matches!(&**inner, GraphPattern::Join(..))),
        "expected LeftJoin reduced to Join on 10k deep Or/And/Not expression"
    );
}

#[test]
fn t007_expr_free_vars_collects_nested_exists_vars() {
    let inner_bgp = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/q".into()),
        o: TermPat::Var("b".into()),
    }]);
    let ex = Expr::Not(Box::new(Expr::Exists(Box::new(inner_bgp))));
    let fv = super::analysis::expr_free_vars(&ex);
    assert!(fv.contains("s") && fv.contains("b"), "got {fv:?}");

    // 代数层验证 try_apply_cse 与 collect_pattern_all_vars 避让 EXISTS 内部 ?__rena_cse_0 / ?__rena_sq_0
    let one = Expr::Term(rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
        lexical: "1".into(),
        datatype: Some(rena_rdf::term::NamedNode(
            "http://www.w3.org/2001/XMLSchema#integer".into(),
        )),
        lang: None,
        dir: None,
    }));
    let sum_expr = Expr::Mul(
        Box::new(Expr::Add(
            Box::new(Expr::Variable(Variable("a".into()))),
            Box::new(one.clone()),
        )),
        Box::new(one),
    );
    let base_bgp = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/p".into()),
        o: TermPat::Var("a".into()),
    }]);
    let exists_pat = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/q".into()),
        o: TermPat::Var("__rena_cse_0".into()),
    }]);
    let alg = GraphPattern::Project {
        projection: vec![
            Variable("s".into()),
            Variable("y".into()),
            Variable("z".into()),
        ],
        inner: Box::new(GraphPattern::Filter {
            expr: Expr::Exists(Box::new(exists_pat)),
            inner: Box::new(GraphPattern::Extend {
                var: Variable("z".into()),
                expr: sum_expr.clone(),
                inner: Box::new(GraphPattern::Extend {
                    var: Variable("y".into()),
                    expr: sum_expr,
                    inner: Box::new(base_bgp),
                }),
            }),
        }),
    };
    let mut cse_counter = 0usize;
    let (out, ch) = super::equiv_cse::run(
        alg,
        &GraphName::Default,
        &mut cse_counter,
        MAX_REWRITE_NODES,
    );
    assert!(ch);
    let dbg = format!("{out:?}");
    assert!(
        dbg.contains("__rena_cse_1"),
        "expected CSE to skip __rena_cse_0 used inside EXISTS and pick __rena_cse_1: {dbg}"
    );
    let mut collected = super::analysis::collect_pattern_all_vars(&out);
    assert!(collected.remove("__rena_cse_0") && collected.contains("__rena_cse_1"));
}

#[test]
fn t007_join_bgp_fusion_respects_bnode_guard() {
    let b1 = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/p".into()),
        o: TermPat::Var("a".into()),
    }]);
    let b2 = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/q".into()),
        o: TermPat::BlankNode("b0".into()),
    }]);
    let mut c = 0usize;
    let (kept, ch1) = super::equiv_cse::run(
        GraphPattern::Join(Box::new(b1.clone()), Box::new(b2)),
        &GraphName::Default,
        &mut c,
        MAX_REWRITE_NODES,
    );
    assert!(!ch1 && matches!(kept, GraphPattern::Join(..)));

    let b3 = GraphPattern::Bgp(vec![TriplePattern {
        s: TermPat::Var("s".into()),
        p: PredicatePat::Iri("http://e/q".into()),
        o: TermPat::Var("b".into()),
    }]);
    let (fused, ch2) = super::equiv_cse::run(
        GraphPattern::Join(Box::new(b1), Box::new(b3)),
        &GraphName::Default,
        &mut c,
        MAX_REWRITE_NODES,
    );
    assert!(ch2 && matches!(fused, GraphPattern::Bgp(ps) if ps.len() == 2));
}
