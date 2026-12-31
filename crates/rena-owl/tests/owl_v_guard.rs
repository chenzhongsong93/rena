//! 批 V 轮内护栏行为锁（OWL-065~067，ADR-V1，Debt #71 清偿锚）。
//!
//! 背景：批 U F3 探针实证旧 eval_rule `out: &mut Vec<Quad>` 轮内裸堆积——多变体规则
//! 叉积 ~|store|² 单次调用内爆堆（12 倍示例语料 OOM 27.9GB），去重/配额均在调用方轮末
//! 才执行，fail-closed 语义轮内不成立。ADR-V1 落地 OutSink（产出点即查重即配额）。
//! 本文件锁护栏语义面（Err 方向/边界/去重全等）；OOM 实证面 = V-T4 F3 探针复跑
//! （预注册矩阵：F3-10k 跑通不 OOM）。

use rena_owl::engine::{DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec};
use rena_owl::error::ReasonerError;
use rena_owl::rule::{atom, cnn, pos, v, Rule, RuleHead, TripleAtom};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}
fn t(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}
// cnn 不加前缀——规则项须全 IRI（eval.rs ex_c 同型）
fn exc(local: &str) -> rena_owl::rule::RuleTerm {
    cnn(&format!("{EX}{local}"))
}

/// 叉积形态规则：(?x ex:p ?y1)(?x ex:p ?y2) → head（两变体同主语同谓语——
/// 批 U F3 prp-fp 病态形态的缩比镜像）
fn fork_rule(head: TripleAtom) -> Rule {
    Rule {
        id: "fork",
        spec_id: "fork",
        body: vec![
            pos(v("x"), exc("p"), v("y1")),
            pos(v("x"), exc("p"), v("y2")),
        ],
        head: RuleHead::Triples(vec![head]),
    }
}
/// 叉积形态数据：ns 个主语 × 每主语 nd 个宾语（谓语 ex:p 恒定）
fn fork_dataset(ns: usize, nd: usize) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("begin_write");
    for i in 0..ns {
        for j in 0..nd {
            tx.insert(&t(&format!("s{i}"), "p", &format!("o{j}")))
                .expect("insert");
        }
    }
    tx.commit().expect("commit");
    ds
}

fn engine_with(rule: Rule) -> (DatalogEngine, u64) {
    let mut e = DatalogEngine::default();
    let id = e
        .register_ruleset(RulesetSpec::Custom {
            name: "t".into(),
            rules: vec![rule],
        })
        .expect("注册");
    (e, id)
}

fn limits(max_derived: u64) -> MaterializeLimits {
    MaterializeLimits {
        max_derived_triples: max_derived,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    }
}

// 覆盖:测试设计§2.4 OWL-065（轮内配额 fail-closed：单次规则求值内叉积产出
// 超阈 → QuotaExceeded Err〔非 panic 非越限〕——护栏产出点生效语义锚）
#[test]
fn owl065_in_round_quota_fail_closed() {
    // 头 (?x ex:r ?y2)：distinct 派生 51×30=1530 ≫ 配额 100；
    // 单次求值的原始叉积实例化 51×30×30=45900 件——旧形态轮内 Vec 全量堆积后
    // 才查重/配额，新形态 sink 产出点第 101 件 distinct 即 Err
    let rule = fork_rule(atom(v("x"), exc("r"), v("y2")));
    let (mut e, id) = engine_with(rule);
    let ds = fork_dataset(51, 30);
    let g = ds.default_graph().expect("graph");
    match e.materialize(&g, id, &limits(100)) {
        Err(ReasonerError::QuotaExceeded { what, max, .. }) => {
            assert_eq!(what, "派生三元组");
            assert_eq!(max, 100);
        }
        other => panic!("应配额熔断，实得派生 {:?}", other.map(|r| r.derived.len())),
    }
}

// 覆盖:测试设计§2.4 OWL-066（产出点去重全等：叉积原始实例化 N·deg² ≫ distinct N——
// sink 去重后派生集 = 主语集，与旧「堆积→drain 查重」终集语义全等 + 内存有界）
#[test]
fn owl066_in_round_dedup_set_equivalent() {
    // 头 (?x ex:r ?x)：原始叉积 20×25²=12500 件实例化，distinct 仅 20
    let rule = fork_rule(atom(v("x"), exc("r"), v("x")));
    let (mut e, id) = engine_with(rule);
    let ds = fork_dataset(20, 25);
    let g = ds.default_graph().expect("graph");
    let res = e.materialize(&g, id, &limits(1_000)).expect("物化");
    assert_eq!(res.derived.len(), 20, "distinct 派生 = 主语数");
    for i in 0..20 {
        let want = t(&format!("s{i}"), "r", &format!("s{i}"));
        assert!(res.derived.contains(&want), "缺 s{i}");
    }
}

// 覆盖:测试设计§2.4 OWL-067（配额边界钉版：derived > max 才 Err——等值放行/减一熔断；
// sink 化后阈值语义与旧轮末检查逐字一致）
#[test]
fn owl067_quota_boundary_exact() {
    // 等值放行
    let (mut e1, id1) = engine_with(fork_rule(atom(v("x"), exc("r"), v("x"))));
    let ds1 = fork_dataset(20, 25);
    let g1 = ds1.default_graph().expect("graph");
    let res = e1.materialize(&g1, id1, &limits(20)).expect("等值应放行");
    assert_eq!(res.derived.len(), 20);
    // 减一熔断
    let (mut e2, id2) = engine_with(fork_rule(atom(v("x"), exc("r"), v("x"))));
    let ds2 = fork_dataset(20, 25);
    let g2 = ds2.default_graph().expect("graph");
    match e2.materialize(&g2, id2, &limits(19)) {
        Err(ReasonerError::QuotaExceeded { .. }) => {}
        other => panic!("减一应熔断，实得派生 {:?}", other.map(|r| r.derived.len())),
    }
}
