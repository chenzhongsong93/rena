//! OWL RL 78 条规则库抽样（批 G T3；规范 Table 4-9 每表 ≥2 条；测试设计§2.4 OWL-025~045）

use rena_owl::engine::{compute_closure, quad_cmp, MaterializeLimits};
use rena_owl::error::ReasonerError;
use rena_owl::owl_rl::{owl_rl_rules, OWL_RL_RULE_IDS};
use rena_owl::rule::{vocab, RlConfig};
use rena_owl::stratify::compile;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}
fn t(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}
fn tv(p: &str, s: &str, o: &str) -> Quad {
    // 词汇谓语版：p 为 vocab 常量 IRI
    Quad::triple(
        Term::NamedNode(nn(s)),
        NamedNode::new(p),
        Term::NamedNode(nn(o)),
    )
}
fn closure(base: &[Quad]) -> Vec<Quad> {
    compute_closure(
        base,
        owl_rl_rules(&RlConfig::default()),
        &MaterializeLimits::default(),
    )
    .expect("物化")
    .derived
}
fn has(derived: &[Quad], s: Term, p: &str, o: Term) -> bool {
    derived
        .iter()
        .any(|q| q.g.is_none() && q.s == s && q.p == NamedNode::new(p) && q.o == o)
}
fn nnt(local: &str) -> Term {
    Term::NamedNode(nn(local))
}
fn voc(iri: &str) -> Term {
    Term::NamedNode(NamedNode::new(iri))
}

// 覆盖:测试设计§2.4 OWL-025（78 条逐条可审计：ID 表 78 条 + 全量配置下 spec_id 全覆盖）
#[test]
fn owl025_rule_ids_complete() {
    assert_eq!(
        OWL_RL_RULE_IDS.len(),
        78,
        "规范 Table 4-9 实数（ADR-G1 取证 1）"
    );
    // 适配：clippy field_reassign_with_default，Default 后逐字段赋值 → 结构体初始化（语义不变）
    let full = RlConfig {
        eq_reflexive: true,
        eq_symmetric: true,
        ..RlConfig::default()
    };
    let rules = owl_rl_rules(&full);
    for id in OWL_RL_RULE_IDS {
        assert!(
            rules.iter().any(|r| r.spec_id == id),
            "规则 {id} 缺内部实例"
        );
    }
    // 实例计数机器锁（评审修复轮 I1：78 ID → 92 实例全配置——cls-uni/cls-oo 各 5 +
    // prp-spo2/prp-key/cls-int1/cls-int2/scm-int/scm-uni 各 2，78+14=92；
    // 批 T ADR-T3 Debt #17①：+12 LIST 任意长度实例〔-any 族〕= 104）
    assert_eq!(
        rules.len(),
        104,
        "全配置实例数（78 ID + LIST 特化 14 + LIST 任意长度 12）"
    );
    // 默认惰化：eq-ref/eq-sym 不在库（ADR-G6）
    let default_rules = owl_rl_rules(&RlConfig::default());
    assert!(!default_rules.iter().any(|r| r.spec_id == "eq-ref"));
    assert!(!default_rules.iter().any(|r| r.spec_id == "eq-sym"));
    assert_eq!(
        default_rules.len(),
        102,
        "默认惰化 eq-ref/eq-sym 后实例数（104-2）"
    );
    assert_eq!(default_rules.len() + 2, rules.len());
}

// 覆盖:测试设计§2.4 OWL-026（Table 4 抽样①：eq-trans）
#[test]
fn owl026_eq_trans() {
    let d = closure(&[
        tv(vocab::OWL_SAMEAS, "a", "b"),
        tv(vocab::OWL_SAMEAS, "b", "c"),
    ]);
    assert!(has(&d, nnt("a"), vocab::OWL_SAMEAS, nnt("c")));
}

// 覆盖:测试设计§2.4 OWL-027（Table 4 抽样②：eq-rep-s/p/o 替换三方向，eq-sym 关闭下仍生效——ADR-G6）
#[test]
fn owl027_eq_rep_spo() {
    let d = closure(&[tv(vocab::OWL_SAMEAS, "a", "a2"), t("a", "p", "b")]);
    assert!(has(&d, nnt("a2"), &format!("{EX}p"), nnt("b")), "eq-rep-s");
    let d = closure(&[tv(vocab::OWL_SAMEAS, "p", "p2"), t("a", "p", "b")]);
    assert!(has(&d, nnt("a"), &format!("{EX}p2"), nnt("b")), "eq-rep-p");
    let d = closure(&[tv(vocab::OWL_SAMEAS, "b", "b2"), t("a", "p", "b")]);
    assert!(has(&d, nnt("a"), &format!("{EX}p"), nnt("b2")), "eq-rep-o");
}

// 覆盖:测试设计§2.4 OWL-028（Table 5 抽样①：prp-dom / prp-rng）
#[test]
fn owl028_prp_dom_rng() {
    let d = closure(&[tv(vocab::RDFS_DOMAIN, "p", "C"), t("x", "p", "y")]);
    assert!(has(&d, nnt("x"), vocab::RDF_TYPE, nnt("C")));
    let d = closure(&[tv(vocab::RDFS_RANGE, "p", "C"), t("x", "p", "y")]);
    assert!(has(&d, nnt("y"), vocab::RDF_TYPE, nnt("C")));
}

// 覆盖:测试设计§2.4 OWL-029（Table 5 抽样②：prp-trp / prp-spo1）
#[test]
fn owl029_prp_trp_spo1() {
    let d = closure(&[
        Quad::triple(
            nnt("p"),
            NamedNode::new(vocab::RDF_TYPE),
            voc(vocab::OWL_TRANSITIVEPROPERTY),
        ),
        t("a", "p", "b"),
        t("b", "p", "c"),
    ]);
    assert!(has(&d, nnt("a"), &format!("{EX}p"), nnt("c")), "prp-trp");
    let d = closure(&[tv(vocab::RDFS_SUBPROPERTYOF, "p1", "p2"), t("x", "p1", "y")]);
    assert!(has(&d, nnt("x"), &format!("{EX}p2"), nnt("y")), "prp-spo1");
}

// 覆盖:测试设计§2.4 OWL-030（Table 5 抽样③：prp-inv1/prp-inv2 双向 + prp-fp 产 sameAs）
#[test]
fn owl030_prp_inv_fp() {
    let d = closure(&[tv(vocab::OWL_INVERSEOF, "p1", "p2"), t("x", "p1", "y")]);
    assert!(has(&d, nnt("y"), &format!("{EX}p2"), nnt("x")), "prp-inv1");
    let d = closure(&[tv(vocab::OWL_INVERSEOF, "p1", "p2"), t("y", "p2", "x")]);
    assert!(has(&d, nnt("x"), &format!("{EX}p1"), nnt("y")), "prp-inv2");
    let d = closure(&[
        Quad::triple(
            nnt("p"),
            NamedNode::new(vocab::RDF_TYPE),
            voc(vocab::OWL_FUNCTIONALPROPERTY),
        ),
        t("x", "p", "y1"),
        t("x", "p", "y2"),
    ]);
    assert!(has(&d, nnt("y1"), vocab::OWL_SAMEAS, nnt("y2")), "prp-fp");
}

// 覆盖:测试设计§2.4 OWL-031（Table 6 抽样①：cls-svf1 存在限制）
#[test]
fn owl031_cls_svf1() {
    let d = closure(&[
        tv(vocab::OWL_SOMEVALUESFROM, "R", "C"),
        tv(vocab::OWL_ONPROPERTY, "R", "p"),
        t("u", "p", "v"),
        Quad::triple(nnt("v"), NamedNode::new(vocab::RDF_TYPE), nnt("C")),
    ]);
    assert!(has(&d, nnt("u"), vocab::RDF_TYPE, nnt("R")));
}

// 覆盖:测试设计§2.4 OWL-032（Table 6 抽样②：cls-int1-l2 交则入 / cls-int2-l2 入则交成员）
#[test]
fn owl032_cls_int_l2() {
    // 列表 _:l = (C1 C2)
    let list = vec![
        tv(vocab::OWL_INTERSECTIONOF, "CI", "l"),
        tv(vocab::RDF_FIRST, "l", "C1"),
        tv(vocab::RDF_REST, "l", "l2"),
        tv(vocab::RDF_FIRST, "l2", "C2"),
        Quad::triple(
            nnt("l2"),
            NamedNode::new(vocab::RDF_REST),
            voc(vocab::RDF_NIL),
        ),
    ];
    let mut base = list.clone();
    base.push(Quad::triple(
        nnt("y"),
        NamedNode::new(vocab::RDF_TYPE),
        nnt("C1"),
    ));
    base.push(Quad::triple(
        nnt("y"),
        NamedNode::new(vocab::RDF_TYPE),
        nnt("C2"),
    ));
    let d = closure(&base);
    assert!(has(&d, nnt("y"), vocab::RDF_TYPE, nnt("CI")), "cls-int1-l2");
    let mut base2 = list;
    base2.push(Quad::triple(
        nnt("y"),
        NamedNode::new(vocab::RDF_TYPE),
        nnt("CI"),
    ));
    let d2 = closure(&base2);
    assert!(
        has(&d2, nnt("y"), vocab::RDF_TYPE, nnt("C1")),
        "cls-int2-l2 成员 1"
    );
    assert!(
        has(&d2, nnt("y"), vocab::RDF_TYPE, nnt("C2")),
        "cls-int2-l2 成员 2"
    );
}

// 覆盖:测试设计§2.4 OWL-033（Table 6 抽样③：cls-oo-l2a 枚举成员 / cls-hv1 值限制）
#[test]
fn owl033_cls_oo_hv1() {
    let d = closure(&[
        tv(vocab::OWL_ONEOF, "E", "l"),
        tv(vocab::RDF_FIRST, "l", "i1"),
        tv(vocab::RDF_REST, "l", "l2"),
        tv(vocab::RDF_FIRST, "l2", "i2"),
        Quad::triple(
            nnt("l2"),
            NamedNode::new(vocab::RDF_REST),
            voc(vocab::RDF_NIL),
        ),
    ]);
    assert!(has(&d, nnt("i1"), vocab::RDF_TYPE, nnt("E")), "cls-oo-l2a");
    assert!(has(&d, nnt("i2"), vocab::RDF_TYPE, nnt("E")), "cls-oo-l2b");
    let d = closure(&[
        tv(vocab::OWL_HASVALUE, "R", "i"),
        tv(vocab::OWL_ONPROPERTY, "R", "p"),
        Quad::triple(nnt("u"), NamedNode::new(vocab::RDF_TYPE), nnt("R")),
    ]);
    assert!(has(&d, nnt("u"), &format!("{EX}p"), nnt("i")), "cls-hv1");
}

// 覆盖:测试设计§2.4 OWL-034（Table 7 抽样：cax-sco / cax-eqc1 / cax-eqc2）
#[test]
fn owl034_cax_sco_eqc() {
    let d = closure(&[
        tv(vocab::RDFS_SUBCLASSOF, "A", "B"),
        Quad::triple(nnt("x"), NamedNode::new(vocab::RDF_TYPE), nnt("A")),
    ]);
    assert!(has(&d, nnt("x"), vocab::RDF_TYPE, nnt("B")), "cax-sco");
    let d = closure(&[
        tv(vocab::OWL_EQUIVALENTCLASS, "A", "B"),
        Quad::triple(nnt("x"), NamedNode::new(vocab::RDF_TYPE), nnt("A")),
    ]);
    assert!(has(&d, nnt("x"), vocab::RDF_TYPE, nnt("B")), "cax-eqc1");
    let d = closure(&[
        tv(vocab::OWL_EQUIVALENTCLASS, "A", "B"),
        Quad::triple(nnt("x"), NamedNode::new(vocab::RDF_TYPE), nnt("B")),
    ]);
    assert!(has(&d, nnt("x"), vocab::RDF_TYPE, nnt("A")), "cax-eqc2");
}

// 覆盖:测试设计§2.4 OWL-035（Table 9 抽样①：scm-sco 传递 / scm-eqc2 互子类→等价）
#[test]
fn owl035_scm_sco_eqc2() {
    let d = closure(&[
        tv(vocab::RDFS_SUBCLASSOF, "A", "B"),
        tv(vocab::RDFS_SUBCLASSOF, "B", "C"),
    ]);
    assert!(
        has(&d, nnt("A"), vocab::RDFS_SUBCLASSOF, nnt("C")),
        "scm-sco"
    );
    let d = closure(&[
        tv(vocab::RDFS_SUBCLASSOF, "A", "B"),
        tv(vocab::RDFS_SUBCLASSOF, "B", "A"),
    ]);
    assert!(
        has(&d, nnt("A"), vocab::OWL_EQUIVALENTCLASS, nnt("B")),
        "scm-eqc2"
    );
}

// 覆盖:测试设计§2.4 OWL-036（Table 9 抽样②：scm-dom1 / scm-rng2 / scm-hv）
#[test]
fn owl036_scm_dom_rng_hv() {
    let d = closure(&[
        tv(vocab::RDFS_DOMAIN, "p", "C1"),
        tv(vocab::RDFS_SUBCLASSOF, "C1", "C2"),
    ]);
    assert!(has(&d, nnt("p"), vocab::RDFS_DOMAIN, nnt("C2")), "scm-dom1");
    let d = closure(&[
        tv(vocab::RDFS_RANGE, "p2", "C"),
        tv(vocab::RDFS_SUBPROPERTYOF, "p1", "p2"),
    ]);
    assert!(has(&d, nnt("p1"), vocab::RDFS_RANGE, nnt("C")), "scm-rng2");
    let d = closure(&[
        tv(vocab::OWL_HASVALUE, "c1", "i"),
        tv(vocab::OWL_ONPROPERTY, "c1", "p1"),
        tv(vocab::OWL_HASVALUE, "c2", "i"),
        tv(vocab::OWL_ONPROPERTY, "c2", "p2"),
        tv(vocab::RDFS_SUBPROPERTYOF, "p1", "p2"),
    ]);
    assert!(
        has(&d, nnt("c1"), vocab::RDFS_SUBCLASSOF, nnt("c2")),
        "scm-hv"
    );
}

// 覆盖:测试设计§2.4 OWL-037（Table 8 抽样：dt-type2 良型派生 + dt-type1 空体公理 + dt-eq 同值）
#[test]
fn owl037_dt_rules() {
    let lit42 = Term::Literal(Literal {
        lexical: "42".into(),
        datatype: Some(NamedNode::new(vocab::XSD_INTEGER)),
        lang: None,

        dir: None,
    });
    let d = closure(&[Quad::triple(nnt("a"), nn("val"), lit42.clone())]);
    // 适配：lit42 后续还要 clone 入基图，has 按值取 s，此处先克隆（断言语义不变）
    assert!(
        has(&d, lit42.clone(), vocab::RDF_TYPE, voc(vocab::XSD_INTEGER)),
        "dt-type2"
    );
    // dt-type1 空体公理：任意基图（含空）产 T(xsd:integer, type, rdfs:Datatype)
    let d = closure(&[]);
    assert!(
        has(
            &d,
            voc(vocab::XSD_INTEGER),
            vocab::RDF_TYPE,
            voc(vocab::RDFS_DATATYPE)
        ),
        "dt-type1"
    );
    // dt-eq：integer 42 == decimal 42.0
    let lit42d = Term::Literal(Literal {
        lexical: "42.0".into(),
        datatype: Some(NamedNode::new(vocab::XSD_DECIMAL)),
        lang: None,

        dir: None,
    });
    let d = closure(&[
        Quad::triple(nnt("a"), nn("val"), lit42.clone()),
        Quad::triple(nnt("b"), nn("val"), lit42d.clone()),
    ]);
    assert!(
        has(&d, lit42, vocab::OWL_SAMEAS, lit42d),
        "dt-eq 跨 datatype 同值"
    );
}

// 覆盖:测试设计§2.4 OWL-038（eq-ref/eq-sym 默认惰化：不产自反/对称 sameAs——ADR-G6）
#[test]
fn owl038_eq_ref_sym_lazy_default() {
    let d = closure(&[t("a", "p", "b")]);
    assert!(
        !d.iter().any(|q| q.p == NamedNode::new(vocab::OWL_SAMEAS)),
        "默认惰化零 sameAs 派生"
    );
    let d = closure(&[tv(vocab::OWL_SAMEAS, "a", "b")]);
    assert!(
        !has(&d, nnt("b"), vocab::OWL_SAMEAS, nnt("a")),
        "eq-sym 惰化不产对称"
    );
}

// 覆盖:测试设计§2.4 OWL-039（惰化可配开启：eq-ref 自反 + eq-sym 对称生效）
#[test]
fn owl039_eq_ref_sym_enabled() {
    // 适配：clippy field_reassign_with_default，同上
    let cfg = RlConfig {
        eq_reflexive: true,
        eq_symmetric: true,
        ..RlConfig::default()
    };
    let d = compute_closure(
        &[t("a", "p", "b")],
        owl_rl_rules(&cfg),
        &MaterializeLimits::default(),
    )
    .expect("物化")
    .derived;
    assert!(
        has(&d, nnt("a"), vocab::OWL_SAMEAS, nnt("a")),
        "eq-ref 主语自反"
    );
    assert!(
        d.iter()
            .any(|q| q.p == NamedNode::new(vocab::OWL_SAMEAS) && q.s == Term::NamedNode(nn("p"))),
        "eq-ref 谓语自反"
    );
    let d2 = compute_closure(
        &[tv(vocab::OWL_SAMEAS, "a", "b")],
        owl_rl_rules(&cfg),
        &MaterializeLimits::default(),
    )
    .expect("物化")
    .derived;
    assert!(
        has(&d2, nnt("b"), vocab::OWL_SAMEAS, nnt("a")),
        "eq-sym 对称"
    );
}

// 覆盖:测试设计§2.4 OWL-040（sameAs 防爆保险：eq-ref 开启 + 低 limits → QuotaExceeded 非越限非 panic）
#[test]
fn owl040_sameas_explosion_breaker() {
    // 适配：clippy field_reassign_with_default，同上
    let cfg = RlConfig {
        eq_reflexive: true,
        ..RlConfig::default()
    };
    let base: Vec<Quad> = (0..20)
        .map(|i| t(&format!("s{i}"), "p", &format!("o{i}")))
        .collect();
    let limits = MaterializeLimits {
        max_derived_triples: 10,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    };
    match compute_closure(&base, owl_rl_rules(&cfg), &limits) {
        Err(ReasonerError::QuotaExceeded { what, .. }) => assert_eq!(what, "派生三元组"),
        other => panic!(
            "应熔断，实得派生 {} 条",
            other.map(|r| r.derived.len()).unwrap_or(0)
        ),
    }
}

// 覆盖:测试设计§2.4 OWL-041（冲突检测：cax-dw → T(x, type, owl:Nothing) + fail_on_conflict 升级 MaterializeConflict）
#[test]
fn owl041_conflict_detection_cax_dw() {
    let base = vec![
        tv(vocab::OWL_DISJOINTWITH, "A", "B"),
        Quad::triple(nnt("x"), NamedNode::new(vocab::RDF_TYPE), nnt("A")),
        Quad::triple(nnt("x"), NamedNode::new(vocab::RDF_TYPE), nnt("B")),
    ];
    let res = compute_closure(
        &base,
        owl_rl_rules(&RlConfig::default()),
        &MaterializeLimits::default(),
    )
    .expect("物化");
    assert!(
        has(
            &res.derived,
            nnt("x"),
            vocab::RDF_TYPE,
            voc(vocab::OWL_NOTHING)
        ),
        "冲突物化"
    );
    assert!(res.stats.conflicts >= 1, "冲突计数进 stats");
    // 适配：clippy field_reassign_with_default，同上
    let cfg = RlConfig {
        fail_on_conflict: true,
        ..RlConfig::default()
    };
    // fail_on_conflict 走注册臂（engine 路径）；compute_closure 独立入口不带该配置——
    // 经 DatalogEngine 验证：
    let mut e = rena_owl::engine::DatalogEngine::default();
    let id = rena_owl::engine::RuleEngine::register_ruleset(
        &mut e,
        rena_owl::engine::RulesetSpec::BuiltinOwlRl(cfg),
    )
    .expect("注册");
    let ds = rena_storage::MemoryDataset::new(1);
    {
        let mut tx = rena_storage::Dataset::begin_write(&ds).expect("tx");
        for q in &base {
            rena_storage::WriteTx::insert(&mut *tx, q).expect("insert");
        }
        rena_storage::WriteTx::commit(tx).expect("commit");
    }
    let g = rena_storage::Dataset::default_graph(&ds).expect("g");
    match rena_owl::engine::RuleEngine::materialize(&mut e, &g, id, &MaterializeLimits::default()) {
        Err(ReasonerError::MaterializeConflict(_)) => {}
        other => panic!("应 MaterializeConflict，实得 {:?}", other.map(|r| r.stats)),
    }
}

// 覆盖:测试设计§2.4 OWL-042（反例：前提不满足不派生——无 TransitiveProperty 声明则无传递派生）
#[test]
fn owl042_negative_no_premise_no_derivation() {
    let d = closure(&[t("a", "p", "b"), t("b", "p", "c")]);
    assert!(!has(&d, nnt("a"), &format!("{EX}p"), nnt("c")));
}

// 覆盖:测试设计§2.4 OWL-043（LIST 链长 3 特化：prp-spo2-l3 三段链生效——ADR-G4）
#[test]
fn owl043_prp_spo2_chain_len3() {
    let d = closure(&[
        tv(vocab::OWL_PROPERTYCHAINAXIOM, "p", "l"),
        tv(vocab::RDF_FIRST, "l", "p1"),
        tv(vocab::RDF_REST, "l", "l2"),
        tv(vocab::RDF_FIRST, "l2", "p2"),
        tv(vocab::RDF_REST, "l2", "l3"),
        tv(vocab::RDF_FIRST, "l3", "p3"),
        Quad::triple(
            nnt("l3"),
            NamedNode::new(vocab::RDF_REST),
            voc(vocab::RDF_NIL),
        ),
        t("x", "p1", "y1"),
        t("y1", "p2", "y2"),
        t("y2", "p3", "y3"),
    ]);
    assert!(
        has(&d, nnt("x"), &format!("{EX}p"), nnt("y3")),
        "prp-spo2-l3"
    );
}

// 覆盖:测试设计§2.4 OWL-044（链长 4 翻转锚：批 T ADR-T3 Debt #17① 清偿后
// 派生成立——原 v1 特化不完备断言按债务原文授权改写；任意长度实例 prp-spo2-any 承接）
#[test]
fn owl044_chain_len4_cut_registered() {
    let d = closure(&[
        tv(vocab::OWL_PROPERTYCHAINAXIOM, "p", "l"),
        tv(vocab::RDF_FIRST, "l", "p1"),
        tv(vocab::RDF_REST, "l", "l2"),
        tv(vocab::RDF_FIRST, "l2", "p2"),
        tv(vocab::RDF_REST, "l2", "l3"),
        tv(vocab::RDF_FIRST, "l3", "p3"),
        tv(vocab::RDF_REST, "l3", "l4"),
        tv(vocab::RDF_FIRST, "l4", "p4"),
        Quad::triple(
            nnt("l4"),
            NamedNode::new(vocab::RDF_REST),
            voc(vocab::RDF_NIL),
        ),
        t("x", "p1", "y1"),
        t("y1", "p2", "y2"),
        t("y2", "p3", "y3"),
        t("y3", "p4", "y4"),
    ]);
    assert!(
        has(&d, nnt("x"), &format!("{EX}p"), nnt("y4")),
        "链长 4 派生成立（批 T Debt #17① 清偿翻转——prp-spo2-any ChainReach 内建）"
    );
}

// 覆盖:测试设计§2.4 OWL-045（全 Horn：78 条全 stratum 0 + 空体 run-once 公理空基图生效）
#[test]
fn owl045_all_horn_stratum_zero_and_run_once() {
    // 适配：clippy field_reassign_with_default，同上
    let cfg = RlConfig {
        eq_reflexive: true,
        eq_symmetric: true,
        ..RlConfig::default()
    };
    let compiled = compile(owl_rl_rules(&cfg)).expect("OWL RL 全 Horn 必可分层（深查 04 §3.8）");
    assert!(
        compiled.strata.iter().all(|&s| s == 0),
        "全 Horn ⇒ 全 stratum 0"
    );
    assert_eq!(compiled.max_stratum, 0);
    // 空基图 run-once 公理：prp-ap 9 + cls-thing 1 + cls-nothing1 1 + dt-type1 33 = 44 条起步
    //（批 T ADR-T2 Debt #16④：dt-type1 头随 Table 8 全集 19→33 授权改写，+14），
    // scm-cls 对 Thing/Nothing 扩散 5 条（Thing: sco/eqc 自反 + Nothing sco Thing；Nothing: sco/eqc 自反）
    let d = closure(&[]);
    assert!(
        has(
            &d,
            voc(vocab::OWL_THING),
            vocab::RDF_TYPE,
            voc(vocab::OWL_CLASS)
        ),
        "cls-thing"
    );
    assert!(
        has(
            &d,
            voc(vocab::OWL_NOTHING),
            vocab::RDFS_SUBCLASSOF,
            voc(vocab::OWL_THING)
        ),
        "scm-cls 扩散"
    );
    assert!(
        has(
            &d,
            voc(vocab::RDFS_LABEL),
            vocab::RDF_TYPE,
            voc(vocab::OWL_ANNOTATIONPROPERTY)
        ),
        "prp-ap"
    );
    // 计数校准位：首跑若不符按实际修正并记录（批 F 套件计数校准先例）
    assert_eq!(
        d.len(),
        49,
        "run-once 44 + scm-cls 扩散 5（批 T dt-type1 33 头）"
    );
    let _ = quad_cmp; // 防未使用警告（计数断言辅助）
}

// 覆盖:批 G 终审 M-1（scm-eqp1 双头 + eqp 对称/传递闭包）
// ① 双头锁：A eqp B ⇒ A spo B 且 B spo A（W3C Table 9 scm-eqp1 双头原文）
#[test]
fn m1_scm_eqp1_double_head() {
    let d = closure(&[tv(vocab::OWL_EQUIVALENTPROPERTY, "A", "B")]);
    assert!(
        has(&d, nnt("A"), vocab::RDFS_SUBPROPERTYOF, nnt("B")),
        "scm-eqp1 头①：eqp⇒spo 正向"
    );
    assert!(
        has(&d, nnt("B"), vocab::RDFS_SUBPROPERTYOF, nnt("A")),
        "scm-eqp1 头②：eqp⇒spo 反向（终审 M-1 修复点）"
    );
}

// 覆盖:批 G 终审 M-1（scm-eqp1 双头 + eqp 对称/传递闭包）
// ② eqp 传递链：A eqp B ∧ B eqp C 经 eqp→spo 双向（scm-eqp1 双头）+ spo 传递（scm-spo）
//    + 互指合成（scm-eqp2）⇒ A eqp C；实例 x A y 经 spo 链 ⇒ x C y
#[test]
fn m1_eqp_transitive_closure() {
    let d = closure(&[
        tv(vocab::OWL_EQUIVALENTPROPERTY, "A", "B"),
        tv(vocab::OWL_EQUIVALENTPROPERTY, "B", "C"),
        t("x", "A", "y"),
    ]);
    // 实例侧：x A y →(prp-eqp1/spo) x B y → x C y
    assert!(
        has(&d, nnt("x"), &format!("{EX}C"), nnt("y")),
        "eqp 传递链实例派生 x C y"
    );
    // schema 侧：A spo C ∧ C spo A ⇒ scm-eqp2 合成 A eqp C
    assert!(
        has(&d, nnt("A"), vocab::OWL_EQUIVALENTPROPERTY, nnt("C")),
        "eqp 传递合成 A eqp C"
    );
}

// 覆盖:批 G 终审 M-1（scm-eqp1 双头 + eqp 对称/传递闭包）
// ③ scm-eqp2 互指合成：A spo B ∧ B spo A ⇒ A eqp B
#[test]
fn m1_scm_eqp2_mutual_spo() {
    let d = closure(&[
        tv(vocab::RDFS_SUBPROPERTYOF, "A", "B"),
        tv(vocab::RDFS_SUBPROPERTYOF, "B", "A"),
    ]);
    assert!(
        has(&d, nnt("A"), vocab::OWL_EQUIVALENTPROPERTY, nnt("B")),
        "scm-eqp2：互指 spo⇒eqp"
    );
}
