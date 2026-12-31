//! RDFS 传递闭包（批 G T4；路线图验收 7 逐字；测试设计§2.4 OWL-046~052）

use rena_owl::engine::{
    compute_closure, DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec,
};
use rena_owl::error::ReasonerError;
use rena_owl::owl_rl::owl_rl_rules;
use rena_owl::rdfs::{rdfs_rules, RDFS_RULE_IDS};
use rena_owl::rule::RlConfig;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";
const RDFS_SC: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_SP: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const RDFS_DOM: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const RDFS_RNG: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const RDF_TY: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const OWL_EQC: &str = "http://www.w3.org/2002/07/owl#equivalentClass";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}
fn tv(p: &str, s: &str, o: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(s)),
        NamedNode::new(p),
        Term::NamedNode(nn(o)),
    )
}
fn closure(base: &[Quad]) -> Vec<Quad> {
    compute_closure(base, rdfs_rules(), &MaterializeLimits::default())
        .expect("物化")
        .derived
}
fn has(derived: &[Quad], s: &str, p: &str, o: &str) -> bool {
    derived.iter().any(|q| {
        q.g.is_none()
            && q.s == Term::NamedNode(nn(s))
            && q.p == NamedNode::new(p)
            && q.o == Term::NamedNode(nn(o))
    })
}

// 覆盖:测试设计§2.4 OWL-046（subClassOf 传递：链长 ≥3——正例逐字）
#[test]
fn owl046_subclass_chain_len3() {
    let d = closure(&[
        tv(RDFS_SC, "A", "B"),
        tv(RDFS_SC, "B", "C"),
        tv(RDFS_SC, "C", "D"),
        tv(RDF_TY, "x", "A"),
    ]);
    assert!(has(&d, "A", RDFS_SC, "C"), "scm-sco 一级");
    assert!(has(&d, "A", RDFS_SC, "D"), "scm-sco 二级");
    assert!(has(&d, "x", RDF_TY, "D"), "cax-sco 实例闭包链尾");
}

// 覆盖:测试设计§2.4 OWL-047（subPropertyOf 传递 + 实例传播）
#[test]
fn owl047_subproperty_chain() {
    let d = closure(&[
        tv(RDFS_SP, "p1", "p2"),
        tv(RDFS_SP, "p2", "p3"),
        tv("http://ex.org/p1", "x", "y"),
    ]);
    assert!(has(&d, "p1", RDFS_SP, "p3"), "scm-spo 传递");
    assert!(has(&d, "x", &format!("{EX}p3"), "y"), "prp-spo1 链尾实例");
}

// 覆盖:测试设计§2.4 OWL-048（domain/range 推导）
#[test]
fn owl048_domain_range() {
    let d = closure(&[tv(RDFS_DOM, "p", "C"), tv("http://ex.org/p", "x", "y")]);
    assert!(has(&d, "x", RDF_TY, "C"), "prp-dom");
    let d = closure(&[tv(RDFS_RNG, "p", "C"), tv("http://ex.org/p", "x", "y")]);
    assert!(has(&d, "y", RDF_TY, "C"), "prp-rng");
}

// 覆盖:测试设计§2.4 OWL-049（equivalentClass 闭包：双向实例继承——路线图验收 7 逐字点名）
#[test]
fn owl049_equivalent_class() {
    let d = closure(&[tv(OWL_EQC, "A", "B"), tv(RDF_TY, "x", "A")]);
    assert!(has(&d, "x", RDF_TY, "B"), "cax-eqc1");
    assert!(has(&d, "A", RDFS_SC, "B"), "scm-eqc1 等价→子类");
    let d = closure(&[tv(OWL_EQC, "A", "B"), tv(RDF_TY, "y", "B")]);
    assert!(has(&d, "y", RDF_TY, "A"), "cax-eqc2");
}

// 覆盖:测试设计§2.4 OWL-050（边界：环不死循环——A subClassOf A / 互指环，逐字边界例）
#[test]
fn owl050_cycles_no_infinite_loop() {
    // 评审修复轮注记：scm-eqc2 入子集（14→15）后恢复任务书原计划断言——
    // 互指 sco 经 scm-eqc2 合成 eqc，eqc 传递边可得，路线图验收 7 字面兑现
    // 自指环：A sco A ∧ A sco A 经 scm-eqc2 产 A eqc A（恰 1 条，不死循环）
    let d = closure(&[tv(RDFS_SC, "A", "A")]);
    assert_eq!(d.len(), 1);
    assert!(has(&d, "A", OWL_EQC, "A"));
    // 互指环闭包有界：A sco A / B sco B（scm-sco）+ A eqc B / B eqc A（scm-eqc2）
    // + A eqc A / B eqc B（scm-eqc2 二轮）= 恰 6 条收束
    let d = closure(&[tv(RDFS_SC, "A", "B"), tv(RDFS_SC, "B", "A")]);
    assert!(has(&d, "A", RDFS_SC, "A"), "互子类环 → scm-sco 自反派生");
    assert!(has(&d, "B", RDFS_SC, "B"), "互子类环 → scm-sco 自反派生");
    assert!(has(&d, "A", OWL_EQC, "B"), "互子类环 → scm-eqc2 等价");
    assert!(has(&d, "B", OWL_EQC, "A"), "互子类环 → scm-eqc2 反向等价");
    assert!(has(&d, "A", OWL_EQC, "A"), "scm-eqc2 二轮自反等价");
    assert!(has(&d, "B", OWL_EQC, "B"), "scm-eqc2 二轮自反等价");
    assert_eq!(d.len(), 6, "环上闭包有界收束（环不死循环）");
}

// 覆盖:路线图验收 7「equivalentClass 传递闭包」（T4 评审修复：scm-eqc2 入子集）
#[test]
fn owl049b_equivalent_class_transitive() {
    // A eqc B ∧ B eqc C：schema 级闭包 = A eqc C 合成（scm-eqc1 双向 sco
    // + scm-sco 传递 + scm-eqc2 互指合成）；实例侧 x a A 传递到 x a C
    let d = closure(&[
        tv(OWL_EQC, "A", "B"),
        tv(OWL_EQC, "B", "C"),
        tv(RDF_TY, "x", "A"),
    ]);
    assert!(has(&d, "A", RDFS_SC, "C"), "scm-eqc1+scm-sco 正向 sco 传递");
    assert!(
        has(&d, "C", RDFS_SC, "A"),
        "scm-eqc1 反向 sco + scm-sco 传递"
    );
    assert!(
        has(&d, "A", OWL_EQC, "C"),
        "scm-eqc2 互指 sco 合成 eqc 传递边"
    );
    assert!(has(&d, "x", RDF_TY, "C"), "cax 实例侧等价传递链尾");
}

// 覆盖:测试设计§2.4 OWL-051（门面 = RL 裁剪子集：15 条 ID + 规则逐条同源 + 注册臂 + 全 stratum 0）
#[test]
fn owl051_rdfs_facade_is_subset() {
    assert_eq!(
        RDFS_RULE_IDS.len(),
        15,
        "12 列名 + cax-eqc1/2 + scm-eqc2（ADR-G5 + T4 评审修复）"
    );
    let rdfs = rdfs_rules();
    let owl = owl_rl_rules(&RlConfig::default());
    assert_eq!(rdfs.len(), 15);
    // 反向命中锁（评审 Minor 1）：每个 ID 必须真的过滤命中，防名单与规则库脱节
    for id in RDFS_RULE_IDS {
        assert!(rdfs.iter().any(|r| r.spec_id == id), "{id} 未被过滤命中");
    }
    for r in &rdfs {
        assert!(RDFS_RULE_IDS.contains(&r.spec_id));
        assert!(
            owl.iter().any(|o| o.id == r.id),
            "规则 {} 须与 RL 库同源（不独立实现）",
            r.id
        );
    }
    // BuiltinRdfs 注册臂（T4 整臂替换验证位）
    let mut e = DatalogEngine::default();
    let id = e
        .register_ruleset(RulesetSpec::BuiltinRdfs)
        .expect("RDFS 注册");
    let rs = e.get_ruleset(id).expect("ruleset");
    assert!(
        rs.strata().iter().all(|&s| s == 0),
        "RDFS 全 Horn stratum 0"
    );
    assert_eq!(rs.rules().len(), 15);
    // RDFS 物化端到端（trait 路径）
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&tv(RDFS_SC, "A", "B")).expect("insert");
        tx.insert(&tv(RDF_TY, "x", "A")).expect("insert");
        tx.commit().expect("commit");
    }
    let g = ds.default_graph().expect("g");
    let res = e
        .materialize(&g, id, &MaterializeLimits::default())
        .expect("物化");
    assert!(has(&res.derived, "x", RDF_TY, "B"));
}

// 覆盖:测试设计§2.4 OWL-052（MaterializeLimits 熔断：超限 QuotaExceeded 带计数，不 panic 不越限）
#[test]
fn owl052_materialize_limits_breaker() {
    // 20 节点 subClassOf 链：闭包 ~190 条派生；limits 50 → 熔断
    let mut base = Vec::new();
    for i in 0..20 {
        base.push(tv(RDFS_SC, &format!("C{i}"), &format!("C{}", i + 1)));
    }
    let limits = MaterializeLimits {
        max_derived_triples: 50,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    };
    match compute_closure(&base, rdfs_rules(), &limits) {
        Err(ReasonerError::QuotaExceeded { what, actual, max }) => {
            assert_eq!(what, "派生三元组");
            assert!(actual > max, "错误详情带已派生计数（深查 07 §10.3-5）");
        }
        other => panic!(
            "应熔断，实得派生 {} 条",
            other.map(|r| r.derived.len()).unwrap_or(0)
        ),
    }
    // 宽 limits 下正常完成（熔断不误伤）
    let ok = compute_closure(&base, rdfs_rules(), &MaterializeLimits::default()).expect("宽限物化");
    assert!(has(&ok.derived, "C0", RDFS_SC, "C20"));
}
