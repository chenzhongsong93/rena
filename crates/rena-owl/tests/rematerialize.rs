//! rematerialize_delta 语义钉扎（批 G 终审 m-1 遗留：trait 方法零调用方零测试，
//! 批 H T7 补库级钉扎）。
//!
//! v1 语义 = 全量重算（ADR-G2 偏差②/ADR-G8⑤）：rematerialize_delta 实现为
//! `let _ = delta; self.materialize(...)`（engine.rs），delta 参数被实现整体忽略、
//! 仅触发与观测留位 v2 增量——本文件钉扎该语义防静默漂移。
//!
//! 评审 I-4 修正：MaterializeStats 仅 {derived_new, rounds, conflicts}（engine.rs
//! L43-49），无 delta 规模字段——「stats 记录触发规模」断言按现状不可写，改为
//! ①stats 与同参 materialize 全量逐字段相等 + ②空 delta 恒等（v1 不短路）。

use rena_owl::engine::{DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec};
use rena_owl::error::ReasonerError;
use rena_owl::rule::{atom, cnn, pos, v, vocab, Rule, RuleHead};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}
/// 默认图三元组（具名 IRI 三字段）
fn t(s: &str, p: NamedNode, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), p, Term::NamedNode(nn(o)))
}
fn t_sco(c1: &str, c2: &str) -> Quad {
    t(c1, vocab::nn(vocab::RDFS_SUBCLASSOF), c2)
}
fn t_type(x: &str, c: &str) -> Quad {
    t(x, vocab::nn(vocab::RDF_TYPE), c)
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
/// scm-sco（subClassOf 传递）+ cax-sco（实例跨类扩散）最小规则对——
/// 用 Custom 而非 BuiltinOwlRl：run-once 公理 30 条会淹没断言焦点，
/// 钉扎对象是 rematerialize_delta 调度语义而非规则库内容
fn sco_rules() -> Vec<Rule> {
    let sco = cnn(vocab::RDFS_SUBCLASSOF);
    let ty = cnn(vocab::RDF_TYPE);
    vec![
        Rule {
            id: "scm-sco",
            spec_id: "scm-sco",
            body: vec![
                pos(v("c1"), sco.clone(), v("c2")),
                pos(v("c2"), sco.clone(), v("c3")),
            ],
            head: RuleHead::Triples(vec![atom(v("c1"), sco.clone(), v("c3"))]),
        },
        Rule {
            id: "cax-sco",
            spec_id: "cax-sco",
            body: vec![
                pos(v("x"), ty.clone(), v("c1")),
                pos(v("c1"), sco.clone(), v("c2")),
            ],
            head: RuleHead::Triples(vec![atom(v("x"), ty, v("c2"))]),
        },
    ]
}
/// derived 含默认图三元组 (s, p, o)
fn contains(derived: &[Quad], s: &str, p: NamedNode, o: &str) -> bool {
    derived.iter().any(|q| {
        q.g.is_none() && q.s == Term::NamedNode(nn(s)) && q.p == p && q.o == Term::NamedNode(nn(o))
    })
}

// 覆盖:批 G 终审 m-1（rematerialize_delta 与 materialize 全量重算结果等价——v1 语义锁）
#[test]
fn rematerialize_delta_equivalent_to_full_materialize() {
    // base：subClassOf 链 A→B→C + 实例 x a A
    let base = base_with(vec![t_sco("A", "B"), t_sco("B", "C"), t_type("x", "A")]);
    let g = base.default_graph().expect("default_graph");
    let limits = MaterializeLimits::default();

    let (mut e_full, id_full) = engine_with(sco_rules());
    let full = e_full
        .materialize(&g, id_full, &limits)
        .expect("materialize");

    let (mut e_delta, id_delta) = engine_with(sco_rules());
    // 触发 quad 任意取（delta 被实现整体忽略——本断言正是锁这一点：
    // 若 v2 改为真增量，derived 与全量的集合等式将立即断裂）
    let trigger = vec![t_type("x", "A")];
    let delta = e_delta
        .rematerialize_delta(&g, id_delta, &trigger, &limits)
        .expect("rematerialize_delta");

    assert_eq!(
        delta.derived, full.derived,
        "v1 = 全量重算：rematerialize_delta 派生须与 materialize 逐 quad 集合等"
    );
    assert!(
        contains(&delta.derived, "x", vocab::nn(vocab::RDF_TYPE), "B"),
        "cax-sco：x a B 须派生"
    );
    assert!(
        contains(&delta.derived, "x", vocab::nn(vocab::RDF_TYPE), "C"),
        "scm-sco + cax-sco 链：x a C 须派生"
    );
    assert!(
        contains(&delta.derived, "A", vocab::nn(vocab::RDFS_SUBCLASSOF), "C"),
        "scm-sco：A subClassOf C 须派生"
    );
}

// 覆盖:批 G 终审 m-1（评审 I-4 修正：MaterializeStats 仅 {derived_new, rounds,
// conflicts}，无 delta 规模字段——「stats 记录触发规模」断言按现状不可写，
// 改为 stats 与同参 materialize 全量一致 + 空 delta 恒等；
// 「delta 触发规模观测」登记为 v2 增量落地时的观测需求，不在钉扎测试内虚构断言）
#[test]
fn rematerialize_delta_stats_and_empty_delta() {
    let base = base_with(vec![t_sco("A", "B"), t_sco("B", "C"), t_type("x", "A")]);
    let g = base.default_graph().expect("default_graph");
    let limits = MaterializeLimits::default();

    let (mut e_full, id_full) = engine_with(sco_rules());
    let full = e_full
        .materialize(&g, id_full, &limits)
        .expect("materialize");

    // ①同 base 同规则同 limits：stats 逐字段相等（MaterializeStats derive PartialEq）
    let (mut e_delta, id_delta) = engine_with(sco_rules());
    let delta = e_delta
        .rematerialize_delta(&g, id_delta, &[t_type("x", "A")], &limits)
        .expect("rematerialize_delta");
    assert_eq!(
        delta.stats, full.stats,
        "v1 = 全量重算：stats 须与同参 materialize 逐字段相等"
    );

    // ②空 delta &[] → Ok 且 derived/stats 与全量一致（v1 不短路，空 delta 恒等）
    let (mut e_empty, id_empty) = engine_with(sco_rules());
    let empty = e_empty
        .rematerialize_delta(&g, id_empty, &[], &limits)
        .expect("空 delta 不得报错（v1 全量重算无短路）");
    assert_eq!(
        empty.derived, full.derived,
        "空 delta 恒等：derived 与全量一致"
    );
    assert_eq!(empty.stats, full.stats, "空 delta 恒等：stats 与全量一致");
}

// 覆盖:批 G 终审 m-1（熔断路径：低 limits 触发 QuotaExceeded Err 非 panic——
// rematerialize_delta 与 materialize 共用 run() 熔断分支，Err 形态钉扎）
#[test]
fn rematerialize_delta_quota_exceeded() {
    let base = base_with(vec![t_sco("A", "B"), t_sco("B", "C"), t_type("x", "A")]);
    let g = base.default_graph().expect("default_graph");
    // 首轮即派生 A sco C + x a B（2 条）> 1 → 确定性触发派生三元组熔断
    let limits = MaterializeLimits {
        max_derived_triples: 1,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    };
    let (mut e, id) = engine_with(sco_rules());
    let err = e
        .rematerialize_delta(&g, id, &[t_type("x", "A")], &limits)
        .expect_err("低 limits 须熔断 Err 非 panic");
    assert!(
        matches!(
            err,
            ReasonerError::QuotaExceeded {
                what: "派生三元组",
                ..
            }
        ),
        "熔断 Err 形态须为 QuotaExceeded{{派生三元组}}，实际: {err:?}"
    );
}
