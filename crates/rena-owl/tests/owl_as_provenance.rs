//! 批 AS（provenance 推理证明链，ADR-AS1~AS5；P2 验收标准第 7 条前半）行为锁：
//! derivation 产出点首录（first-wins）+ explain 后向遍历（Evee 路线）+ RDF-star
//! 对外表达 + 会话三岔路径维护 + 记录护栏。
//!
//! OWL-083~094；既有 owl_v_guard / owl_w_dred / rematerialize 零退化
//!（derivation 记录 off 时行为逐字不变——OutSink prov None 臂）。

use rena_owl::engine::{DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec};
use rena_owl::error::ReasonerError;
use rena_owl::materialization::{MaterializeMode, ReasonerSession};
use rena_owl::provenance::{
    explain_quad, proof_to_quads, ProofNode, ProofPremise, PROOF_BASED_ON, PROOF_DERIVED_BY,
};
use rena_owl::rule::{cnn, neg, pos, v, vocab, BuiltinAtom, LiteralCheck, Rule, RuleHead};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::sync::Arc;

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn q_p(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

fn t_sco(c1: &str, c2: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(c1)),
        vocab::nn(vocab::RDFS_SUBCLASSOF),
        Term::NamedNode(nn(c2)),
    )
}

fn limits_full() -> MaterializeLimits {
    MaterializeLimits {
        max_derived_triples: 1_000_000,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    }
}

/// 传递规则（(x P y)&(y P z) → (x P z)——OWL-083/084/088 基座）
fn trans_rule(id: &'static str, p: &str) -> Rule {
    let pred = cnn(&format!("{EX}{p}"));
    Rule {
        id,
        spec_id: id,
        body: vec![
            pos(v("x"), pred.clone(), v("y")),
            pos(v("y"), pred.clone(), v("z")),
        ],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(v("x"), pred, v("z"))]),
    }
}

/// 会话 + 单事务应用一次 (del, ins)（update.rs 调用序：remove → insert →
/// on_write → commit 逐字——owl_w_dred.rs 同款）
fn apply<D: Dataset>(
    session: &mut ReasonerSession<'_, D>,
    ds: &D,
    del: &[Quad],
    ins: &[Quad],
) -> Result<(), ReasonerError> {
    let mut tx = ds
        .begin_write()
        .map_err(|e| ReasonerError::Storage(e.to_string()))?;
    for q in del {
        tx.remove(q)
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
    }
    for q in ins {
        tx.insert(q)
            .map_err(|e| ReasonerError::Storage(e.to_string()))?;
    }
    session.on_write(&mut *tx, del, ins)?;
    tx.commit()
        .map_err(|e| ReasonerError::Storage(e.to_string()))?;
    Ok(())
}

fn asserted(q: &Quad) -> ProofPremise {
    ProofPremise::Asserted(q.clone())
}

fn derived(node: ProofNode) -> ProofPremise {
    ProofPremise::Derived(Box::new(node))
}

fn quad_tt(q: &Quad) -> Term {
    Term::Triple(Arc::new(TripleTerm::new(
        q.s.clone(),
        q.p.clone(),
        q.o.clone(),
    )))
}

fn proof_quad(s: &Quad, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s: quad_tt(s),
        p: NamedNode::new(p.to_string()),
        o,
    }
}

// ---------------------------------------------------------------------------
// OWL-083：derivation 记录基础——RDFS 会话 scm-sco 两断言前提
// ---------------------------------------------------------------------------
#[test]
fn owl083_derivation_basic() {
    let ds = MemoryDataset::new(1);
    let mut session =
        ReasonerSession::new_rdfs(&ds, MaterializeMode::Eager, limits_full()).expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[t_sco("c1", "c2"), t_sco("c2", "c3")],
    )
    .expect("写入");
    let target = t_sco("c1", "c3");
    assert!(session.is_derived(&target), "c1⊑c3 须为派生");
    let proof = session.explain(&target).expect("explain");
    assert_eq!(
        proof,
        ProofNode {
            conclusion: target,
            rule: "scm-sco".to_string(),
            premises: vec![asserted(&t_sco("c1", "c2")), asserted(&t_sco("c2", "c3"))],
        }
    );
}

// ---------------------------------------------------------------------------
// OWL-084：多跳链证明——派生前提递归展开（深度 2）
// ---------------------------------------------------------------------------
#[test]
fn owl084_multi_hop_proof() {
    let ds = MemoryDataset::new(1);
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits_full(),
    )
    .expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c"), q_p("c", "p", "d")],
    )
    .expect("写入");
    let target = q_p("a", "p", "d");
    let proof = session.explain(&target).expect("explain a p d");
    // a p d = trans(a p c[派生], c p d[断言])；a p c = trans(a p b, b p c)
    assert_eq!(
        proof,
        ProofNode {
            conclusion: target,
            rule: "trans".to_string(),
            premises: vec![
                derived(ProofNode {
                    conclusion: q_p("a", "p", "c"),
                    rule: "trans".to_string(),
                    premises: vec![asserted(&q_p("a", "p", "b")), asserted(&q_p("b", "p", "c")),],
                }),
                asserted(&q_p("c", "p", "d")),
            ],
        }
    );
}

// ---------------------------------------------------------------------------
// OWL-085：first-wins——同 quad 双规则可达只记首条（规则序决定首录）
// ---------------------------------------------------------------------------
#[test]
fn owl085_first_wins() {
    let ds = MemoryDataset::new(1);
    let head_r = |id: &'static str| Rule {
        id,
        spec_id: id,
        body: vec![pos(v("x"), cnn(&format!("{EX}p")), v("y"))],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(
            v("x"),
            cnn(&format!("{EX}r")),
            v("y"),
        )]),
    };
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![head_r("r-first"), head_r("r-second")],
        limits_full(),
    )
    .expect("会话");
    apply(&mut session, &ds, &[], &[q_p("a", "p", "b")]).expect("写入");
    let target = q_p("a", "r", "b");
    let proof = session.explain(&target).expect("explain");
    assert_eq!(proof.rule, "r-first", "first-wins：首条推导保留");
    assert_eq!(proof.premises, vec![asserted(&q_p("a", "p", "b"))]);
}

// ---------------------------------------------------------------------------
// OWL-086：Reference 引用收口——共享子证明在 DAG 树状展开中以引用形态出现
//（有限性保证：同一派生不重复展开）
// ---------------------------------------------------------------------------
#[test]
fn owl086_reference_shared_subproof() {
    let ds = MemoryDataset::new(1);
    let mk = |id: &'static str, bp: &str, bo: &str, hp: &str| Rule {
        id,
        spec_id: id,
        body: vec![
            pos(v("x"), cnn(&format!("{EX}{bp}")), v("y")),
            pos(v("y"), cnn(&format!("{EX}{bo}")), v("w")),
        ],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(
            v("x"),
            cnn(&format!("{EX}{hp}")),
            v("w"),
        )]),
    };
    // trans(p·p→p) / fan(p·q→r) / top(r·r→s，共享主语双前提)：a s d 的证明两
    // 分支都经共享子证明 a p c
    let top = Rule {
        id: "top",
        spec_id: "top",
        body: vec![
            pos(v("x"), cnn(&format!("{EX}r")), v("w1")),
            pos(v("x"), cnn(&format!("{EX}r")), v("w2")),
            // w1 ≠ w2：排除同 quad 双绑定实例（(a r d, a r d)——否则首录被自重复
            // 实例占据，偏离共享子证明目标形态）
            rena_owl::rule::BodyAtom::Builtin(BuiltinAtom::Distinct { a: "w1", b: "w2" }),
        ],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(
            v("x"),
            cnn(&format!("{EX}s")),
            v("w1"),
        )]),
    };
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p"), mk("fan", "p", "q", "r"), top],
        limits_full(),
    )
    .expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[
            q_p("a", "p", "b"),
            q_p("b", "p", "c"),
            q_p("c", "q", "d"),
            q_p("c", "q", "e"),
        ],
    )
    .expect("写入");
    let target = q_p("a", "s", "d");
    let proof = session.explain(&target).expect("explain a s d");
    let ProofPremise::Derived(d1) = &proof.premises[0] else {
        panic!("前提一须为派生 a r d");
    };
    let ProofPremise::Derived(d2) = &proof.premises[1] else {
        panic!("前提二须为派生 a r e");
    };
    assert_eq!(d1.conclusion, q_p("a", "r", "d"));
    assert_eq!(d2.conclusion, q_p("a", "r", "e"));
    // 分支一展开 a p c 为 Derived；分支二的 a p c 收口为 Reference（共享子证明）
    assert_eq!(d1.premises.len(), 2);
    assert_eq!(d2.premises.len(), 2);
    assert!(
        matches!(&d2.premises[0], ProofPremise::Reference(q) if *q == q_p("a", "p", "c")),
        "共享子证明 a p c 须以 Reference 收口，实 {:?}",
        d2.premises[0]
    );
    assert!(matches!(&d1.premises[0], ProofPremise::Derived(_)));
}

// ---------------------------------------------------------------------------
// OWL-087：explain 语义门——断言/未知/未同步三态 fail-closed（非静默）
// ---------------------------------------------------------------------------
#[test]
fn owl087_not_derived_gates() {
    let ds = MemoryDataset::new(1);
    // ①未同步（无物化记录）
    let session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits_full(),
    )
    .expect("会话");
    match session.explain(&q_p("a", "p", "c")) {
        Err(ReasonerError::NotDerived(msg)) => assert!(msg.contains("未同步")),
        other => panic!("未同步须 NotDerived，实 {other:?}"),
    }
    // ②同步后：断言 quad / 未知 quad
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits_full(),
    )
    .expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c")],
    )
    .expect("写入");
    match session.explain(&q_p("a", "p", "b")) {
        Err(ReasonerError::NotDerived(msg)) => assert!(msg.contains("非本会话派生")),
        other => panic!("断言 quad 须 NotDerived，实 {other:?}"),
    }
    match session.explain(&q_p("x", "p", "y")) {
        Err(ReasonerError::NotDerived(_)) => {}
        other => panic!("未知 quad 须 NotDerived，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// OWL-088：proof_to_quads——RDF-star 扁平化（derivedBy/basedOn + 嵌套 triple
// term + 图位）
// ---------------------------------------------------------------------------
#[test]
fn owl088_proof_to_quads() {
    let ds = MemoryDataset::new(1);
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits_full(),
    )
    .expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c"), q_p("c", "p", "d")],
    )
    .expect("写入");
    let proof = session.explain(&q_p("a", "p", "d")).expect("explain");
    let quads = proof_to_quads(&proof, None).expect("proof_to_quads");
    // 2 节点 × 1 derivedBy + 4 前提 basedOn = 6
    assert_eq!(quads.len(), 6, "quad 数 = 节点数 + 前提总数，实 {quads:?}");
    let has = |needle: &Quad| quads.iter().any(|q| q == needle);
    assert!(has(&proof_quad(
        &q_p("a", "p", "d"),
        PROOF_DERIVED_BY,
        Term::NamedNode(NamedNode::new("urn:rena:rule:trans")),
    )));
    assert!(has(&proof_quad(
        &q_p("a", "p", "d"),
        PROOF_BASED_ON,
        quad_tt(&q_p("a", "p", "c")),
    )));
    assert!(has(&proof_quad(
        &q_p("a", "p", "d"),
        PROOF_BASED_ON,
        quad_tt(&q_p("c", "p", "d")),
    )));
    assert!(has(&proof_quad(
        &q_p("a", "p", "c"),
        PROOF_DERIVED_BY,
        Term::NamedNode(NamedNode::new("urn:rena:rule:trans")),
    )));
    assert!(has(&proof_quad(
        &q_p("a", "p", "c"),
        PROOF_BASED_ON,
        quad_tt(&q_p("a", "p", "b")),
    )));
    // 图位变体：指定图 → 全部落图
    let g = Some(nn("proofs"));
    let quads_g = proof_to_quads(&proof, g.clone()).expect("proof_to_quads");
    assert!(quads_g.iter().all(|q| q.g == g));
    assert_eq!(quads_g.len(), 6);
}

// ---------------------------------------------------------------------------
// OWL-089：增量路径合并——纯插入新派生可 explain + 转断言条目剔除
// ---------------------------------------------------------------------------
#[test]
fn owl089_incremental_merge() {
    let ds = MemoryDataset::new(1);
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits_full(),
    )
    .expect("会话");
    // 首写（未同步 → 全量重算路径）
    apply(
        &mut session,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c")],
    )
    .expect("写入 1");
    assert!(session.explain(&q_p("a", "p", "c")).is_ok());
    // 纯插入（已同步 → 增量路径）：新派生记录合并
    apply(&mut session, &ds, &[], &[q_p("c", "p", "d")]).expect("写入 2");
    let proof = session
        .explain(&q_p("a", "p", "d"))
        .expect("增量派生可 explain");
    assert_eq!(proof.rule, "trans");
    // a p c 是派生 → 证明树递归展开（增路径 derivation 合并后可见）
    assert_eq!(
        proof.premises,
        vec![
            derived(ProofNode {
                conclusion: q_p("a", "p", "c"),
                rule: "trans".to_string(),
                premises: vec![asserted(&q_p("a", "p", "b")), asserted(&q_p("b", "p", "c")),],
            }),
            asserted(&q_p("c", "p", "d")),
        ]
    );
    // 转断言：插入既有派生 → 标记位 + derivation 同步剔除
    apply(&mut session, &ds, &[], &[q_p("a", "p", "c")]).expect("写入 3");
    assert!(!session.is_derived(&q_p("a", "p", "c")), "转断言后非派生");
    match session.explain(&q_p("a", "p", "c")) {
        Err(ReasonerError::NotDerived(msg)) => assert!(msg.contains("非本会话派生")),
        other => panic!("转断言 quad 须 NotDerived，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// OWL-090：删除路径维护——复活重推导记录就位 + 回收旧派生条目剔除
// ---------------------------------------------------------------------------
#[test]
fn owl090_deletion_derivation() {
    let ds = MemoryDataset::new(1);
    let sym = Rule {
        id: "sym",
        spec_id: "sym",
        body: vec![pos(v("x"), cnn(&format!("{EX}p")), v("y"))],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(
            v("y"),
            cnn(&format!("{EX}p")),
            v("x"),
        )]),
    };
    let mut session =
        ReasonerSession::new_custom(&ds, MaterializeMode::Eager, "as", vec![sym], limits_full())
            .expect("会话");
    apply(&mut session, &ds, &[], &[q_p("a", "p", "b")]).expect("写入");
    assert!(
        session.explain(&q_p("b", "p", "a")).is_ok(),
        "首物化记录在位"
    );
    // ①删派生 b p a → 复活（重推导 R 面）+ derivation 新记录（重推导覆盖合并）
    apply(&mut session, &ds, &[q_p("b", "p", "a")], &[]).expect("删除派生");
    assert!(session.is_derived(&q_p("b", "p", "a")), "entailment 复活");
    let proof = session
        .explain(&q_p("b", "p", "a"))
        .expect("复活面重推导记录在位");
    assert_eq!(proof.rule, "sym");
    assert_eq!(proof.premises, vec![asserted(&q_p("a", "p", "b"))]);
    // ②删断言 a p b → 无支撑派生回收 + derivation 条目剔除
    apply(&mut session, &ds, &[q_p("a", "p", "b")], &[]).expect("删除断言");
    assert!(!session.is_derived(&q_p("b", "p", "a")), "级联回收");
    match session.explain(&q_p("b", "p", "a")) {
        Err(ReasonerError::NotDerived(_)) => {}
        other => panic!("回收面须 NotDerived，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// OWL-091：重算路径全量替换——混合写后派生面每条可 explain（键集与标记位同步）
// ---------------------------------------------------------------------------
#[test]
fn owl091_recompute_replace() {
    let ds = MemoryDataset::new(1);
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits_full(),
    )
    .expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c")],
    )
    .expect("写入 1");
    // 混合写（del+ins 双非空 → 全量重算路径）
    apply(
        &mut session,
        &ds,
        &[q_p("a", "p", "b")],
        &[q_p("b", "p", "d"), q_p("d", "p", "e")],
    )
    .expect("写入 2");
    let derived: Vec<Quad> = session.derived_quads().cloned().collect();
    assert!(!derived.is_empty(), "混合写后仍有派生面");
    // 全量替换语义：派生面每条有记录（无截断配置），非派生面全 NotDerived
    for q in &derived {
        assert!(
            session.explain(q).is_ok(),
            "重算替换后派生面全可 explain：{q:?}"
        );
    }
    let g = ds.default_graph().expect("图");
    for q in rena_owl::engine::read_all_quads(&g) {
        if !derived.contains(&q) {
            assert!(session.explain(&q).is_err(), "断言面不可 explain：{q:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// OWL-092：记录护栏——低 max_derivation_records：推理继续 + 截断标记 + 未记录
// quad 诚实 Err（NotDerived 记录缺失文案）
// ---------------------------------------------------------------------------
#[test]
fn owl092_record_quota() {
    let ds = MemoryDataset::new(1);
    let limits = MaterializeLimits {
        max_derived_triples: 1_000_000,
        max_rounds: 10_000,
        max_derivation_records: 1,
    };
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![trans_rule("trans", "p")],
        limits,
    )
    .expect("会话");
    apply(
        &mut session,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c"), q_p("c", "p", "d")],
    )
    .expect("写入");
    // 派生集正确性不受记录面影响（3 条派生全在图上）
    let g = ds.default_graph().expect("图");
    let all = rena_owl::engine::read_all_quads(&g);
    for q in [q_p("a", "p", "c"), q_p("b", "p", "d"), q_p("a", "p", "d")] {
        assert!(all.contains(&q), "派生集不受护栏影响：{q:?}");
    }
    // 截断标记（stats 诚实观测）
    assert!(
        session
            .last_stats()
            .is_some_and(|s| s.derivation_records_truncated),
        "stats 须携带截断标记"
    );
    // 首条（预算内）可 explain；后续派生诚实 NotDerived（记录缺失文案）
    assert!(session.explain(&q_p("a", "p", "c")).is_ok());
    match session.explain(&q_p("a", "p", "d")) {
        Err(ReasonerError::NotDerived(msg)) => {
            assert!(msg.contains("记录缺失"), "文案区分截断缺失，实 {msg}")
        }
        other => panic!("未记录派生须 NotDerived，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// OWL-093：SRL 规则集 fail-closed——库级 compute 派生面非空但 derivations 恒空
//（ADR-AS5：SRL 解释器独立数据结构体系，derivation 记录归后续批）
// ---------------------------------------------------------------------------
#[test]
fn owl093_srl_fail_closed() {
    // 测试桥（srl_eval.rs 同款——eval_srl_fn 单源直达）
    struct SparqlBridge(rena_storage::memory::MemoryGraph);
    impl rena_owl::srl::SrlFnEvaluator for SparqlBridge {
        fn eval_fn(
            &self,
            name: &str,
            args: Vec<Option<Term>>,
        ) -> Result<Option<Term>, ReasonerError> {
            rena_sparql::exec::eval_srl_fn(&self.0, name, args)
                .map_err(|e| ReasonerError::Unsupported(format!("委托层静态错穿透：{e}")))
        }
    }
    let mut engine = DatalogEngine::default();
    engine.set_srl_fn_evaluator(Arc::new(SparqlBridge(
        MemoryDataset::new(1)
            .default_graph()
            .expect("default_graph"),
    )));
    let srl = "PREFIX : <http://example/>\n\
               RULE { ?x :connected ?z } WHERE { ?x :link ?z }";
    let id = engine
        .register_ruleset(RulesetSpec::SrlText(srl.to_string()))
        .expect("注册");
    let base = vec![Quad::triple(
        Term::NamedNode(NamedNode::new("http://example/a")),
        NamedNode::new("http://example/link"),
        Term::NamedNode(NamedNode::new("http://example/b")),
    )];
    let result = engine.compute(&base, id, &limits_full()).expect("SRL 物化");
    assert!(!result.derived.is_empty(), "SRL 派生面非空（有物化）");
    assert!(
        result.derivations.is_empty(),
        "SRL 路径 derivations 恒空（ADR-AS5）"
    );
    // 库级 explain 对空表 fail-closed
    match explain_quad(&result.derivations, &result.derived[0]) {
        Err(ReasonerError::NotDerived(_)) => {}
        other => panic!("SRL 派生 explain 须 NotDerived，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// OWL-094：premises 语义边界——Neg/Builtin 不进前提集（正前提 only）+ 首正原子
// 图位一致（默认图单图语义）
// ---------------------------------------------------------------------------
#[test]
fn owl094_premises_boundary() {
    let ds = MemoryDataset::new(1);
    // ①Neg 原子不进前提集
    let neg_rule = Rule {
        id: "with-neg",
        spec_id: "with-neg",
        body: vec![
            pos(v("x"), cnn(&format!("{EX}p")), v("y")),
            neg(v("x"), cnn(&format!("{EX}q")), v("y")),
        ],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(
            v("x"),
            cnn(&format!("{EX}r")),
            v("y"),
        )]),
    };
    let mut session = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "as",
        vec![neg_rule],
        limits_full(),
    )
    .expect("会话");
    apply(&mut session, &ds, &[], &[q_p("a", "p", "b")]).expect("写入");
    let proof = session.explain(&q_p("a", "r", "b")).expect("explain");
    assert_eq!(
        proof.premises,
        vec![asserted(&q_p("a", "p", "b"))],
        "Neg 原子不进前提集"
    );
    // ②Builtin（LiteralType）不进前提集
    let ds2 = MemoryDataset::new(1);
    let lit_rule = Rule {
        id: "with-builtin",
        spec_id: "with-builtin",
        body: vec![
            pos(v("x"), cnn(&format!("{EX}p")), v("y")),
            rena_owl::rule::BodyAtom::Builtin(BuiltinAtom::LiteralType {
                lit: "y",
                dt: "dtv",
                check: LiteralCheck::WellTyped,
            }),
        ],
        head: RuleHead::Triples(vec![rena_owl::rule::atom(
            v("x"),
            cnn(&format!("{EX}s")),
            v("y"),
        )]),
    };
    let mut session2 = ReasonerSession::new_custom(
        &ds2,
        MaterializeMode::Eager,
        "as",
        vec![lit_rule],
        limits_full(),
    )
    .expect("会话");
    let int_lit = Term::Literal(Literal {
        lexical: "1".to_string(),
        datatype: Some(NamedNode::new(vocab::XSD_INTEGER)),
        lang: None,
        dir: None,
    });
    let input = Quad::triple(Term::NamedNode(nn("a")), nn("p"), int_lit);
    apply(&mut session2, &ds2, &[], std::slice::from_ref(&input)).expect("写入");
    let target = Quad::triple(
        Term::NamedNode(nn("a")),
        nn("s"),
        Term::Literal(Literal {
            lexical: "1".to_string(),
            datatype: Some(NamedNode::new(vocab::XSD_INTEGER)),
            lang: None,
            dir: None,
        }),
    );
    let proof2 = session2.explain(&target).expect("explain");
    assert_eq!(proof2.premises, vec![asserted(&input)]);
    // ③图位一致：结论与前提同图（默认图 g=None——引擎单图物化语义）
    assert_eq!(proof2.conclusion.g, proof2.premises[0].quad_ref().g);
}

/// 前提 quad 引用（测试辅助）
trait QuadRef {
    fn quad_ref(&self) -> &Quad;
}
impl QuadRef for ProofPremise {
    fn quad_ref(&self) -> &Quad {
        match self {
            ProofPremise::Asserted(q) | ProofPremise::Reference(q) => q,
            ProofPremise::Derived(n) => &n.conclusion,
        }
    }
}

#[test]
fn owl_i152_id_fact_store_provenance_and_zero_records_mode() {
    let rules = vec![trans_rule("trans", "p")];
    let ds = MemoryDataset::new(1);
    let mut s = ReasonerSession::new_custom(
        &ds,
        MaterializeMode::Eager,
        "t",
        rules.clone(),
        limits_full(),
    )
    .unwrap();
    apply(
        &mut s,
        &ds,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c"), q_p("c", "p", "d")],
    )
    .unwrap();
    let proof = s.explain(&q_p("a", "p", "d")).unwrap();
    assert_eq!(proof.rule, "trans");
    let st = s.export_derived_state_arc();
    let hot = s.hot_id_facts().unwrap();
    assert_eq!(st.committed_size, hot.len());

    // 增量 DRed 删除一条边：b-p->c 删除后，仅剩断言 a-p->b 和 c-p->d
    apply(&mut s, &ds, &[q_p("b", "p", "c")], &[]).unwrap();
    assert!(s.explain(&q_p("a", "p", "d")).is_err());

    // max_derivation_records = 0 零分配模式：派生完全等价且 explain 为 NotDerived
    let ds0 = MemoryDataset::new(1);
    let zero_limits = MaterializeLimits {
        max_derived_triples: 10_000,
        max_rounds: 1_000,
        max_derivation_records: 0,
    };
    let mut s0 =
        ReasonerSession::new_custom(&ds0, MaterializeMode::Eager, "t0", rules, zero_limits)
            .unwrap();
    apply(
        &mut s0,
        &ds0,
        &[],
        &[q_p("a", "p", "b"), q_p("b", "p", "c"), q_p("c", "p", "d")],
    )
    .unwrap();
    assert!(s0.is_derived(&q_p("a", "p", "d")));
    assert!(matches!(
        s0.explain(&q_p("a", "p", "d")),
        Err(ReasonerError::NotDerived(_))
    ));
}
