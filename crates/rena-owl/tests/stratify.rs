//! stratification 正反例（批 G T1；详设 §3.4.6/§3.4.7；测试设计§2.4 OWL-001~012）

use rena_owl::error::ReasonerError;
use rena_owl::rule::{atom, cnn, neg, pos, v, vocab, BodyAtom, Rule, RuleHead};
use rena_owl::stratify::{build_dep_graph, compile};

const EX: &str = "http://ex.org/";

/// 造规则（spec_id = id；head 为三元组列表）
fn r(id: &'static str, body: Vec<BodyAtom>, head: Vec<rena_owl::rule::TripleAtom>) -> Rule {
    Rule {
        id,
        spec_id: id,
        body,
        head: RuleHead::Triples(head),
    }
}

fn ex_nn(local: &str) -> rena_owl::rule::RuleTerm {
    cnn(&format!("{EX}{local}"))
}

// 覆盖:测试设计§2.4 OWL-001（正：链式正依赖产出 stratum 表，open 边构建正确）
#[test]
fn owl001_open_chain_strata() {
    // r1: T(?x, type, ?c) → T(?x, typeDerived, ?c)（谓语 ex:d1）
    // r2: T(?x, d1, ?c) → T(?x, d2, ?c)（消费 r1 头）
    let r1 = r(
        "r1",
        vec![pos(v("x"), cnn(vocab::RDF_TYPE), v("c"))],
        vec![atom(v("x"), ex_nn("d1"), v("c"))],
    );
    let r2 = r(
        "r2",
        vec![pos(v("x"), ex_nn("d1"), v("c"))],
        vec![atom(v("x"), ex_nn("d2"), v("c"))],
    );
    let compiled = compile(vec![r1, r2]).expect("可分层");
    assert_eq!(compiled.strata, vec![0, 0]); // open 边不提升（s(p) ≥ s(q) 即满足）
    assert!(compiled.dep_graph.open[1].contains(&0)); // r2 →open→ r1
    assert!(compiled.dep_graph.open[0].is_empty());
    assert_eq!(compiled.max_stratum, 0);
}

// 覆盖:测试设计§2.4 OWL-002（open 边自依赖合法：scm-sco 式传递规则 stratum 0）
#[test]
fn owl002_open_self_loop_allowed() {
    let sco = r(
        "sco",
        vec![
            pos(v("c1"), cnn(vocab::RDFS_SUBCLASSOF), v("c2")),
            pos(v("c2"), cnn(vocab::RDFS_SUBCLASSOF), v("c3")),
        ],
        vec![atom(v("c1"), cnn(vocab::RDFS_SUBCLASSOF), v("c3"))],
    );
    let compiled = compile(vec![sco]).expect("open 自环可分层");
    assert_eq!(compiled.strata, vec![0]);
    assert!(compiled.dep_graph.open[0].contains(&0)); // 自依赖 open 边如实记录
}

// 覆盖:测试设计§2.4 OWL-003（closed 边升层：Neg 消费者比被消费者高一层）
#[test]
fn owl003_closed_edge_raises_stratum() {
    let produce = r(
        "produce",
        vec![pos(v("x"), ex_nn("base"), v("y"))],
        vec![atom(v("x"), ex_nn("derived"), v("y"))],
    );
    let consume_neg = r(
        "consume_neg",
        vec![
            pos(v("x"), ex_nn("base"), v("y")),
            neg(v("x"), ex_nn("derived"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("missing"), v("y"))],
    );
    let compiled = compile(vec![produce, consume_neg]).expect("可分层");
    assert_eq!(compiled.strata, vec![0, 1]); // closed 边 +1
    assert!(compiled.dep_graph.closed[1].contains(&0));
}

// 覆盖:测试设计§2.4 OWL-004（反：自否环注册拒绝，错误含环上规则清单）
#[test]
fn owl004_self_negation_cycle_rejected() {
    let self_neg = r(
        "self_neg",
        vec![
            pos(v("x"), ex_nn("base"), v("y")),
            neg(v("x"), ex_nn("out"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("out"), v("y"))],
    );
    match compile(vec![self_neg]) {
        Err(ReasonerError::StratificationError { cycle }) => {
            assert_eq!(cycle, vec!["self_neg".to_string()]);
        }
        other => panic!("应注册拒绝，实得 {other:?}"),
    }
}

// 覆盖:测试设计§2.4 OWL-005（反：互否环注册拒绝，清单含双规则）
#[test]
fn owl005_mutual_negation_cycle_rejected() {
    let a = r(
        "a",
        vec![
            pos(v("x"), ex_nn("seed"), v("y")),
            neg(v("x"), ex_nn("b"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("a"), v("y"))],
    );
    let b = r(
        "b",
        vec![
            pos(v("x"), ex_nn("seed"), v("y")),
            neg(v("x"), ex_nn("a"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("b"), v("y"))],
    );
    match compile(vec![a, b]) {
        Err(ReasonerError::StratificationError { cycle }) => {
            assert_eq!(cycle, vec!["a".to_string(), "b".to_string()]); // 排序后确定性
        }
        other => panic!("应注册拒绝，实得 {other:?}"),
    }
}

// 覆盖:测试设计§2.4 OWL-006（正：三层 closed 链产出精确 stratum 表 + 边集精确）
#[test]
fn owl006_three_level_closed_chain() {
    let r0 = r(
        "r0",
        vec![pos(v("x"), ex_nn("s0"), v("y"))],
        vec![atom(v("x"), ex_nn("l0"), v("y"))],
    );
    let r1 = r(
        "r1",
        vec![
            pos(v("x"), ex_nn("s0"), v("y")),
            neg(v("x"), ex_nn("l0"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("l1"), v("y"))],
    );
    let r2 = r(
        "r2",
        vec![
            pos(v("x"), ex_nn("s0"), v("y")),
            neg(v("x"), ex_nn("l1"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("l2"), v("y"))],
    );
    let compiled = compile(vec![r0, r1, r2]).expect("可分层");
    assert_eq!(compiled.strata, vec![0, 1, 2]);
    assert_eq!(compiled.max_stratum, 2);
}

// 覆盖:测试设计§2.4 OWL-007（OWL RL 全 Horn 在低 stratum：代表性子集全 0；全量 78 条锁定在 T3 owl_rl_stratify_all_zero）
#[test]
fn owl007_horn_subset_all_stratum_zero() {
    let cax_sco = r(
        "cax-sco",
        vec![
            pos(v("c1"), cnn(vocab::RDFS_SUBCLASSOF), v("c2")),
            pos(v("x"), cnn(vocab::RDF_TYPE), v("c1")),
        ],
        vec![atom(v("x"), cnn(vocab::RDF_TYPE), v("c2"))],
    );
    let prp_dom = r(
        "prp-dom",
        vec![
            pos(v("p"), cnn(vocab::RDFS_DOMAIN), v("c")),
            pos(v("x"), v("p"), v("y")),
        ],
        vec![atom(v("x"), cnn(vocab::RDF_TYPE), v("c"))],
    );
    let scm_sco = r(
        "scm-sco",
        vec![
            pos(v("c1"), cnn(vocab::RDFS_SUBCLASSOF), v("c2")),
            pos(v("c2"), cnn(vocab::RDFS_SUBCLASSOF), v("c3")),
        ],
        vec![atom(v("c1"), cnn(vocab::RDFS_SUBCLASSOF), v("c3"))],
    );
    let compiled = compile(vec![cax_sco, prp_dom, scm_sco]).expect("Horn 集可分层");
    assert!(compiled.strata.iter().all(|&s| s == 0));
}

// 覆盖:测试设计§2.4 OWL-008（反：head 变量越界 = UnsafeRule 注册拒绝，详设 §3.4.7 安全条件）
#[test]
fn owl008_unsafe_head_variable_rejected() {
    let bad = r(
        "bad",
        vec![pos(v("x"), cnn(vocab::RDF_TYPE), v("c"))],
        vec![atom(v("y"), cnn(vocab::RDF_TYPE), v("c"))],
    ); // ?y 未在体绑定
    match compile(vec![bad]) {
        Err(ReasonerError::UnsafeRule { rule, var }) => {
            assert_eq!(rule, "bad");
            assert_eq!(var, "y");
        }
        other => panic!("应 UnsafeRule 拒绝，实得 {other:?}"),
    }
}

// 覆盖:测试设计§2.4 OWL-009（边界：空规则集合法，详设 §3.4.10「空规则集注册合法」）
#[test]
fn owl009_empty_ruleset_legal() {
    let compiled = compile(vec![]).expect("空规则集合法");
    assert!(compiled.rules.is_empty());
    assert!(compiled.strata.is_empty());
    assert_eq!(compiled.max_stratum, 0);
}

// 覆盖:测试设计§2.4 OWL-010（依赖图构建：const 谓语精确匹配；变量谓语体保守依赖全部有头规则）
#[test]
fn owl010_dep_graph_predicate_matching() {
    // producer 头谓语 ex:p1；consumer_const 体 ex:p1（依赖）；consumer_other 体 ex:p9（不依赖）；
    // consumer_var 体变量谓语（保守依赖 producer）
    let producer = r(
        "producer",
        vec![pos(v("x"), ex_nn("seed"), v("y"))],
        vec![atom(v("x"), ex_nn("p1"), v("y"))],
    );
    let consumer_const = r(
        "consumer_const",
        vec![pos(v("x"), ex_nn("p1"), v("y"))],
        vec![atom(v("x"), ex_nn("o1"), v("y"))],
    );
    let consumer_other = r(
        "consumer_other",
        vec![pos(v("x"), ex_nn("p9"), v("y"))],
        vec![atom(v("x"), ex_nn("o2"), v("y"))],
    );
    let consumer_var = r(
        "consumer_var",
        vec![pos(v("x"), v("p"), v("y"))],
        vec![atom(v("x"), ex_nn("o3"), v("y"))],
    );
    let rules = vec![producer, consumer_const, consumer_other, consumer_var];
    let g = build_dep_graph(&rules);
    assert!(g.open[1].contains(&0));
    assert!(!g.open[2].contains(&0));
    assert!(g.open[3].contains(&0)); // 变量谓语保守依赖
}

// 覆盖:测试设计§2.4 OWL-011（环上规则清单精确：三环成员全列，下游依赖者不入清单）
#[test]
fn owl011_cycle_list_excludes_downstream() {
    let a = r(
        "a",
        vec![
            pos(v("x"), ex_nn("s"), v("y")),
            neg(v("x"), ex_nn("c"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("a"), v("y"))],
    );
    let b = r(
        "b",
        vec![
            pos(v("x"), ex_nn("s"), v("y")),
            neg(v("x"), ex_nn("a"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("b"), v("y"))],
    );
    let c = r(
        "c",
        vec![
            pos(v("x"), ex_nn("s"), v("y")),
            neg(v("x"), ex_nn("b"), v("y")),
        ],
        vec![atom(v("x"), ex_nn("c"), v("y"))],
    );
    let downstream = r(
        "downstream",
        vec![pos(v("x"), ex_nn("a"), v("y"))],
        vec![atom(v("x"), ex_nn("d"), v("y"))],
    );
    match compile(vec![a, b, c, downstream]) {
        Err(ReasonerError::StratificationError { cycle }) => {
            assert_eq!(
                cycle,
                vec!["a".to_string(), "b".to_string(), "c".to_string()]
            );
        }
        other => panic!("应注册拒绝，实得 {other:?}"),
    }
}

// 覆盖:测试设计§2.4 OWL-012（边界：冲突头不作依赖目标；空体规则 ground head 合法 / 非 ground 拒绝）
#[test]
fn owl012_conflict_head_and_empty_body_rules() {
    // 冲突头规则：无三元组头 ⇒ 无人依赖它，注册合法
    let conflict = Rule {
        id: "conflict",
        spec_id: "conflict",
        body: vec![
            pos(v("x"), cnn(vocab::OWL_SAMEAS), v("y")),
            pos(v("x"), cnn(vocab::OWL_DIFFERENTFROM), v("y")),
        ],
        head: RuleHead::Conflict { focus: "x" },
    };
    // 空体 ground head（cls-thing 形态）合法
    let ground = r(
        "ground",
        vec![],
        vec![atom(
            ex_nn("C"),
            cnn(vocab::RDF_TYPE),
            cnn(vocab::OWL_CLASS),
        )],
    );
    let compiled = compile(vec![conflict, ground]).expect("合法");
    assert_eq!(compiled.strata, vec![0, 0]);
    assert!(compiled.dep_graph.open.iter().all(|s| s.is_empty()));
    // 空体非 ground head 拒绝
    let bad = r(
        "bad",
        vec![],
        vec![atom(v("x"), cnn(vocab::RDF_TYPE), ex_nn("C"))],
    );
    assert!(matches!(
        compile(vec![bad]),
        Err(ReasonerError::UnsafeRule { .. })
    ));
}

// 覆盖:测试设计§2.4 OWL-012 补（反：非空体全 Neg 规则注册拒绝——零正原子无绑定起点、
// 无首正原子定图，半朴素 delta 无位可限；UnsafeRule 显式拒绝不静默分叉，对齐不变量 8，
// 评审修复轮 I2）
#[test]
fn owl012_neg_only_body_rejected() {
    // 全常量 Neg 原子（无变量，可绕过既有绑定校验 ①③）+ ground 头——仍须被校验⑤拒绝
    let neg_only = r(
        "neg_only",
        vec![neg(ex_nn("a"), ex_nn("p"), ex_nn("b"))],
        vec![atom(ex_nn("a"), ex_nn("q"), ex_nn("b"))],
    );
    assert!(matches!(
        compile(vec![neg_only]),
        Err(ReasonerError::UnsafeRule { .. })
    ));
}

// —— 批 T T4（ADR-T4，Debt #19 清偿）：迭代化 + 注册配额 ——

use rena_owl::stratify::compile_with_limits;

/// 覆盖:测试设计§2.4 OWL-067（闭边长链迭代化锚：Kahn 拓扑序倒序松弛零递归——
/// strata[i]=i 逐层递升）。常驻档 N=2000（build_dep_graph O(n²) 注册面单次成本）；
/// 深度锚 20_000 档 = #[ignore] 伴生（memo DFS 递归在该深度必栈溢出——迭代化实证，
/// 手跑 `-- --ignored owl067_deep`）。
fn deep_chain_rules(n: usize) -> Vec<Rule> {
    let mut rules = Vec::with_capacity(n);
    for i in 0..n {
        let body_pred = if i == 0 {
            format!("{EX}seed")
        } else {
            format!("{EX}p{}", i - 1)
        };
        let head_pred = format!("{EX}p{i}");
        // 体 = Pos(x, type, c) + Neg(x, p_{i-1}, c)——validate_rule ⑤ 非空体
        // 必带正原子 + Neg 变量先绑（变量两绑于 Pos）；闭边仅与 ex:p* 族成链
        rules.push(Rule {
            id: Box::leak(format!("r{i}").into_boxed_str()),
            spec_id: "deep-chain",
            body: vec![
                pos(v("x"), cnn(vocab::RDF_TYPE), v("c")),
                BodyAtom::Neg(atom(v("x"), cnn(&body_pred), v("c"))),
            ],
            head: RuleHead::Triples(vec![atom(
                v("x"),
                cnn(Box::leak(head_pred.into_boxed_str())),
                v("c"),
            )]),
        });
    }
    rules
}

#[test]
fn owl067_deep_chain_iterative() {
    const N: usize = 2_000;
    let compiled = compile_with_limits(deep_chain_rules(N), 100_000, 100_000)
        .expect("闭边链迭代化分层（递归面关闭）");
    assert_eq!(compiled.max_stratum as usize, N - 1);
    for (i, &s) in compiled.strata.iter().enumerate() {
        assert_eq!(s as usize, i, "strata[{i}] 递升");
    }
}

/// OWL-067 深度锚（#[ignore] 手跑档：20_000 闭边链——O(n²) 建图分钟级，
/// 仅 CI 全量 --ignored / 手跑；递归 DFS 旧实现该深度栈溢出，迭代化零递归通过）
#[test]
#[ignore]
fn owl067_deep_chain_iterative_20k() {
    const N: usize = 20_000;
    let compiled = compile_with_limits(deep_chain_rules(N), 100_000, 100_000)
        .expect("20k 闭边链迭代化分层（深度锚）");
    assert_eq!(compiled.max_stratum as usize, N - 1);
}

/// 覆盖:测试设计§2.4 OWL-068（规则数配额：超限 fail-closed 注册拒绝）
#[test]
fn owl068_quota_rules_rejected() {
    let mk = |i: usize| {
        r(
            Box::leak(format!("q{i}").into_boxed_str()),
            vec![pos(v("x"), cnn(vocab::RDF_TYPE), v("c"))],
            vec![atom(
                v("x"),
                cnn(Box::leak(format!("{EX}d{i}").into_boxed_str())),
                v("c"),
            )],
        )
    };
    let rules: Vec<Rule> = (0..4).map(mk).collect();
    match compile_with_limits(rules, 3, 1_000) {
        Err(ReasonerError::QuotaExceeded { what, actual, max }) => {
            assert_eq!(what, "注册规则数");
            assert_eq!((actual, max), (4, 3));
        }
        other => panic!("规则数超限须 QuotaExceeded 拒绝，实得 {other:?}"),
    }
}

/// 覆盖:测试设计§2.4 OWL-069（层数配额：3 层闭边链 max_strata=2 拒绝；
/// 边界 max_strata=3 放行——钉版边界两态）
#[test]
fn owl069_quota_strata_rejected() {
    let mk_chain = || {
        (0..3)
            .map(|i| {
                let body_pred = if i == 0 {
                    format!("{EX}seed")
                } else {
                    format!("{EX}s{}", i - 1)
                };
                Rule {
                    id: Box::leak(format!("s{i}").into_boxed_str()),
                    spec_id: "quota-chain",
                    body: vec![
                        pos(v("x"), cnn(vocab::RDF_TYPE), v("c")),
                        BodyAtom::Neg(atom(v("x"), cnn(&body_pred), v("c"))),
                    ],
                    head: RuleHead::Triples(vec![atom(
                        v("x"),
                        cnn(Box::leak(format!("{EX}s{i}").into_boxed_str())),
                        v("c"),
                    )]),
                }
            })
            .collect::<Vec<Rule>>()
    };
    match compile_with_limits(mk_chain(), 100, 2) {
        Err(ReasonerError::QuotaExceeded { what, actual, max }) => {
            assert_eq!(what, "注册规则层数");
            assert_eq!((actual, max), (3, 2));
        }
        other => panic!("层数超限须 QuotaExceeded 拒绝，实得 {other:?}"),
    }
    let ok = compile_with_limits(mk_chain(), 100, 3).expect("边界 max_strata=3 放行");
    assert_eq!(ok.max_stratum, 2);
}
