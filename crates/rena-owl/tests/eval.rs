//! 半朴素求值正反例 + 朴素对拍（批 G T2；详设 §3.4.6；测试设计§2.4 OWL-013~024）

use rena_owl::engine::{
    compute_closure, compute_closure_naive, DatalogEngine, MaterializeLimits, RuleEngine,
    RulesetSpec,
};
use rena_owl::rule::{
    atom, cnn, neg, pos, v, vocab, BodyAtom, BuiltinAtom, LiteralCheck, Rule, RuleHead, RuleTerm,
    TripleAtom,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}
fn t(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}
fn lit(lex: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,

        dir: None,
    })
}
fn r(id: &'static str, body: Vec<BodyAtom>, head: Vec<TripleAtom>) -> Rule {
    Rule {
        id,
        spec_id: id,
        body,
        head: RuleHead::Triples(head),
    }
}
fn ex_c(local: &str) -> RuleTerm {
    cnn(&format!("{EX}{local}"))
}
fn base_with(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("begin_write");
    for q in quads {
        tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}
fn engine_with(rules: Vec<Rule>) -> (DatalogEngine, u64) {
    let mut e = DatalogEngine::default();
    let id = e
        .register_ruleset(RulesetSpec::Custom {
            name: "t".into(),
            rules,
        })
        .expect("注册");
    (e, id)
}
/// 传递闭包规则（prp-trp 形态定制谓语 ex:tc）
fn tc_rule() -> Rule {
    r(
        "tc",
        vec![
            pos(v("x"), ex_c("tc"), v("y")),
            pos(v("y"), ex_c("tc"), v("z")),
        ],
        vec![atom(v("x"), ex_c("tc"), v("z"))],
    )
}
fn contains(derived: &[Quad], s: &str, p: &str, o: &str) -> bool {
    derived.iter().any(|q| {
        q.g.is_none()
            && q.s == Term::NamedNode(nn(s))
            && q.p == nn(p)
            && q.o == Term::NamedNode(nn(o))
    })
}

// 覆盖:测试设计§2.4 OWL-013（delta 迭代收敛：传递链逐级派生，轮数 > 1）
#[test]
fn owl013_delta_iteration_converges() {
    let (mut e, id) = engine_with(vec![tc_rule()]);
    let ds = base_with(vec![
        t("a", "tc", "b"),
        t("b", "tc", "c"),
        t("c", "tc", "d"),
    ]);
    let g = ds.default_graph().expect("graph");
    let res = e
        .materialize(&g, id, &MaterializeLimits::default())
        .expect("物化");
    assert!(contains(&res.derived, "a", "tc", "c"));
    assert!(contains(&res.derived, "b", "tc", "d"));
    assert!(contains(&res.derived, "a", "tc", "d"));
    assert_eq!(res.derived.len(), 3);
    assert!(res.stats.rounds >= 2, "delta 迭代须多轮收敛");
    assert_eq!(res.stats.derived_new, 3);
}

// 覆盖:测试设计§2.4 OWL-014（与朴素求值结果等价：小图手工规则集对拍）
#[test]
fn owl014_semi_naive_equals_naive() {
    let rules = vec![tc_rule()];
    let base = vec![
        t("a", "tc", "b"),
        t("b", "tc", "c"),
        t("c", "tc", "d"),
        t("d", "tc", "e"),
    ];
    let semi =
        compute_closure(&base, rules.clone(), &MaterializeLimits::default()).expect("半朴素");
    let naive = compute_closure_naive(&base, rules, &MaterializeLimits::default()).expect("朴素");
    assert_eq!(semi.derived, naive.derived);
}

// 覆盖:测试设计§2.4 OWL-015（幂等：对 base ∪ derived 二次物化 derived_new = 0）
#[test]
fn owl015_idempotent_fixpoint() {
    let rules = vec![tc_rule()];
    let base = vec![t("a", "tc", "b"), t("b", "tc", "c")];
    let first =
        compute_closure(&base, rules.clone(), &MaterializeLimits::default()).expect("一次物化");
    let mut base2 = base.clone();
    base2.extend(first.derived.clone());
    let second = compute_closure(&base2, rules, &MaterializeLimits::default()).expect("二次物化");
    assert_eq!(second.stats.derived_new, 0, "不动点：二次物化零新增");
    assert!(second.derived.is_empty());
}

// 覆盖:测试设计§2.4 OWL-016（终止性：属性环闭包 = 环的完全图，O(k²) 须能完成——深查 07 §6 边界 3）
#[test]
fn owl016_cycle_closure_terminates() {
    let rules = vec![tc_rule()];
    let base = vec![t("a", "tc", "b"), t("b", "tc", "c"), t("c", "tc", "a")];
    let res = compute_closure(&base, rules, &MaterializeLimits::default()).expect("物化");
    // 3 节点完全有向图（含自环）= 9 条，base 3 → 派生 6
    assert_eq!(res.derived.len(), 6);
    assert!(contains(&res.derived, "a", "tc", "a"));
    assert!(contains(&res.derived, "b", "tc", "b"));
}

// 覆盖:测试设计§2.4 OWL-017（边界：空规则集恒等返回，详设 §3.4.10「materialize 恒等返回基图句柄」）
#[test]
fn owl017_empty_ruleset_identity() {
    let base = vec![t("a", "tc", "b")];
    let res = compute_closure(&base, vec![], &MaterializeLimits::default()).expect("空规则集");
    assert!(res.derived.is_empty());
    assert_eq!(res.stats.derived_new, 0);
}

// 覆盖:测试设计§2.4 OWL-018（自依赖规则：scm-sco 式传递，链长 4 派生 3 条）
#[test]
fn owl018_self_dependent_rule() {
    let sco = r(
        "sco",
        vec![
            pos(v("c1"), ex_c("sco"), v("c2")),
            pos(v("c2"), ex_c("sco"), v("c3")),
        ],
        vec![atom(v("c1"), ex_c("sco"), v("c3"))],
    );
    let base = vec![t("A", "sco", "B"), t("B", "sco", "C"), t("C", "sco", "D")];
    let res = compute_closure(&base, vec![sco], &MaterializeLimits::default()).expect("物化");
    assert_eq!(res.derived.len(), 3);
    assert!(contains(&res.derived, "A", "sco", "D"));
}

// 覆盖:测试设计§2.4 OWL-019（差分：随机数据驱动半朴素 vs 朴素，固定种子可复现——ADR-G7）
#[test]
fn owl019_differential_random_data() {
    // xorshift64（手写不引新依赖，ADR-G7）
    struct Xor(u64);
    impl Xor {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }
    let mut rng = Xor(0x9E3779B97F4A7C15);
    let preds = ["tc", "sco"];
    let mut base = Vec::new();
    for _ in 0..40 {
        let s = rng.next() % 8;
        let p = preds[(rng.next() % 2) as usize];
        let o = rng.next() % 8;
        base.push(t(&format!("n{s}"), p, &format!("n{o}")));
    }
    base.sort_by(rena_owl::engine::quad_cmp);
    base.dedup();
    let sco = r(
        "sco",
        vec![
            pos(v("c1"), ex_c("sco"), v("c2")),
            pos(v("c2"), ex_c("sco"), v("c3")),
        ],
        vec![atom(v("c1"), ex_c("sco"), v("c3"))],
    );
    let rules = vec![tc_rule(), sco];
    let semi =
        compute_closure(&base, rules.clone(), &MaterializeLimits::default()).expect("半朴素");
    let naive = compute_closure_naive(&base, rules, &MaterializeLimits::default()).expect("朴素");
    assert_eq!(
        semi.derived, naive.derived,
        "差分对拍：两求值器派生集合必须一致"
    );
}

// 覆盖:测试设计§2.4 OWL-020（NAF 分层语义：低层定点后缺席检测——d 已派生则 m 不派生）
#[test]
fn owl020_negation_after_lower_stratum_fixpoint() {
    let produce = r(
        "produce",
        vec![pos(v("x"), ex_c("s"), v("y"))],
        vec![atom(v("x"), ex_c("d"), v("y"))],
    );
    let consume_neg = r(
        "consume_neg",
        vec![
            pos(v("x"), ex_c("s"), v("y")),
            neg(v("x"), ex_c("d"), v("y")),
        ],
        vec![atom(v("x"), ex_c("m"), v("y"))],
    );
    let base = vec![t("a", "s", "b")];
    let res = compute_closure(
        &base,
        vec![produce, consume_neg],
        &MaterializeLimits::default(),
    )
    .expect("分层物化");
    assert!(contains(&res.derived, "a", "d", "b"), "低层先派生 d");
    assert!(
        !contains(&res.derived, "a", "m", "b"),
        "d 已在低层派生 ⇒ 缺席检测不成立"
    );
}

// 覆盖:测试设计§2.4 OWL-021（半朴素不重复推导：链长 3 派生轮数恰为 3——含末轮空 delta）
#[test]
fn owl021_semi_naive_no_redundant_rounds() {
    let rules = vec![tc_rule()];
    let base = vec![t("a", "tc", "b"), t("b", "tc", "c"), t("c", "tc", "d")];
    let res = compute_closure(&base, rules, &MaterializeLimits::default()).expect("物化");
    // round1 派生 a→c/b→d；round2 派生 a→d；round3 空 delta 收束
    assert_eq!(res.stats.rounds, 3);
    assert_eq!(res.derived.len(), 3);
}

// 覆盖:测试设计§2.4 OWL-022（多规则交互：类层次 + 实例继承联合闭包）
#[test]
fn owl022_multi_rule_interaction() {
    let sco = r(
        "sco",
        vec![
            pos(v("c1"), ex_c("sco"), v("c2")),
            pos(v("c2"), ex_c("sco"), v("c3")),
        ],
        vec![atom(v("c1"), ex_c("sco"), v("c3"))],
    );
    let inst = r(
        "inst",
        vec![
            pos(v("c1"), ex_c("sco"), v("c2")),
            pos(v("x"), cnn(vocab::RDF_TYPE), v("c1")),
        ],
        vec![atom(v("x"), cnn(vocab::RDF_TYPE), v("c2"))],
    );
    let base = vec![
        t("A", "sco", "B"),
        t("B", "sco", "C"),
        Quad::triple(
            Term::NamedNode(nn("x")),
            nn_vocab_type(),
            Term::NamedNode(nn("A")),
        ),
    ];
    let res = compute_closure(&base, vec![sco, inst], &MaterializeLimits::default()).expect("物化");
    assert!(contains(&res.derived, "A", "sco", "C"));
    assert!(res
        .derived
        .iter()
        .any(|q| q.s == Term::NamedNode(nn("x")) && q.o == Term::NamedNode(nn("C"))));
}

fn nn_vocab_type() -> NamedNode {
    vocab::nn(vocab::RDF_TYPE)
}

// 覆盖:测试设计§2.4 OWL-023（变量谓语规则：eq-rep-p 形态——别名替换经变量谓语体原子）
#[test]
fn owl023_variable_predicate_rule() {
    let rep_p = r(
        "rep_p",
        vec![
            pos(v("p"), ex_c("alias"), v("p2")),
            pos(v("s"), v("p"), v("o")),
        ],
        vec![atom(v("s"), v("p2"), v("o"))],
    );
    let base = vec![t("oldProp", "alias", "newProp"), t("x", "oldProp", "y")];
    let res = compute_closure(&base, vec![rep_p], &MaterializeLimits::default()).expect("物化");
    assert!(contains(&res.derived, "x", "newProp", "y"));
}

// 覆盖:测试设计§2.4 OWL-024（内建谓词求值：LiteralType 良/病型 + SameValue/DifferentValue 规范化值）
#[test]
fn owl024_builtin_atoms() {
    let xsd_integer = "http://www.w3.org/2001/XMLSchema#integer";
    let xsd_decimal = "http://www.w3.org/2001/XMLSchema#decimal";
    // 良型 → T(?o, type, ?dt)
    let well = r(
        "well",
        vec![
            pos(v("s"), v("p"), v("o")),
            BodyAtom::Builtin(BuiltinAtom::LiteralType {
                lit: "o",
                dt: "dt",
                check: LiteralCheck::WellTyped,
            }),
        ],
        vec![atom(v("o"), cnn(vocab::RDF_TYPE), v("dt"))],
    );
    // 同值 → sameAs（广义 RDF 字面量主语保留，T2 目标段登记）
    let same = r(
        "same",
        vec![
            pos(v("s1"), v("p1"), v("o1")),
            pos(v("s2"), v("p2"), v("o2")),
            BodyAtom::Builtin(BuiltinAtom::SameValue { a: "o1", b: "o2" }),
        ],
        vec![atom(v("o1"), cnn(vocab::OWL_SAMEAS), v("o2"))],
    );
    let base = vec![
        Quad::triple(Term::NamedNode(nn("a")), nn("val"), lit("42", xsd_integer)),
        Quad::triple(
            Term::NamedNode(nn("b")),
            nn("val"),
            lit("42.0", xsd_decimal),
        ),
        Quad::triple(Term::NamedNode(nn("c")), nn("val"), lit("abc", xsd_integer)), // 病型
    ];
    let res =
        compute_closure(&base, vec![well, same], &MaterializeLimits::default()).expect("物化");
    // 良型派生：42/42.0 各产 type 三元组；"abc"^^integer 病型不产
    let typed: Vec<&Quad> = res
        .derived
        .iter()
        .filter(|q| q.p == vocab::nn(vocab::RDF_TYPE))
        .collect();
    assert_eq!(typed.len(), 2);
    assert!(!res
        .derived
        .iter()
        .any(|q| q.s == lit("abc", xsd_integer) && q.p == vocab::nn(vocab::RDF_TYPE)));
    // 同值派生：integer 42 == decimal 42.0（i128/f64 双轨规范化，ADR-G1）
    assert!(res.derived.iter().any(|q| q.s == lit("42", xsd_integer)
        && q.p == vocab::nn(vocab::OWL_SAMEAS)
        && q.o == lit("42.0", xsd_decimal)));
    // 病型字面量无数据值 ⇒ 不参与 SameValue
    assert!(!res
        .derived
        .iter()
        .any(|q| q.s == lit("abc", xsd_integer) && q.p == vocab::nn(vocab::OWL_SAMEAS)));
}
