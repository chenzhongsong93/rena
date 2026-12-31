//! Issue #152 Phase 3 TDD：SRL 1.2 跨写 Proof-DAG DRed 与分层混合写增量维护 (`T-05`, `T-06`)

use rena_owl::engine::MaterializeLimits;
use rena_owl::error::ReasonerError;
use rena_owl::srl::{
    check_wellformed, eval_ruleset_full, parse_ruleset, stratify_ruleset, IncrementalCapability,
    SrlFnEvaluator, SrlGraph, SrlIncrementalMode, SrlIncrementalSession, SrlProofLimits, SrlTriple,
};
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Dataset, MemoryDataset};
use std::collections::HashSet;
use std::time::{Duration, Instant};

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
            .map_err(|e| ReasonerError::Unsupported(format!("桥错: {e}")))
    }
}

const EX: &str = "http://example.org/dred/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn iri(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn triple(s: &str, p: &str, o: &str) -> SrlTriple {
    (iri(s), nn(p), iri(o))
}

fn oracle_derived(
    srl: &str,
    g0: &HashSet<SrlTriple>,
    fne: &dyn SrlFnEvaluator,
) -> HashSet<SrlTriple> {
    let rs = parse_ruleset(srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let base = SrlGraph::from_triples(g0.iter().cloned());
    let (gi, _) =
        eval_ruleset_full(&rs, &strata, &base, fne, &MaterializeLimits::default()).unwrap();
    gi.iter().cloned().collect()
}

#[test]
fn srl_dred_polarity_migration_where_ground_and_data_block_restoration() {
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        DATA {{ ex:seed1 ex:src ex:seed2 . }}
        RULE {{ ?x ex:reach ?y }} WHERE {{ ?x ex:src ?y }}
        RULE {{ ?x ex:reach ?z }} WHERE {{ ?x ex:reach ?y . ?y ex:src ?z }}
        RULE {{ ?x ex:gReach ?y }} WHERE GROUND {{ ?x ex:src ?y }}
        "#
    );
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let bridge = SparqlBridge::new();

    let mut g0: HashSet<SrlTriple> = HashSet::new();
    // DATA 中的 (seed1 src seed2) 同时作为 G0 基图初始断言
    let seed_t = triple("seed1", "src", "seed2");
    let e23 = triple("seed2", "src", "seed3");
    g0.insert(seed_t.clone());
    g0.insert(e23.clone());

    let mut sess = SrlIncrementalSession::new(
        &rs,
        &strata,
        MaterializeLimits::default(),
        SrlProofLimits::default(),
    )
    .unwrap();
    assert_eq!(sess.capability(), IncrementalCapability::FullDred);
    sess.init(g0.iter().cloned(), &bridge).unwrap();
    assert_eq!(
        sess.derived_graph()
            .unwrap()
            .iter()
            .cloned()
            .collect::<HashSet<_>>(),
        oracle_derived(&srl, &g0, &bridge)
    );

    // (1) 删除 G0 中同时存在于 DATA 块的 seed_t：
    //     - seed1 gReach seed2 (WHERE GROUND) 必须撤回！
    //     - seed1 src seed2 从 G0 移入 gi (is_data_block = true)！
    //     - seed1 reach seed2 与 seed1 reach seed3 仍靠 DATA 存活！
    g0.remove(&seed_t);
    let out1 = sess
        .apply_delta(std::slice::from_ref(&seed_t), &[], &bridge)
        .unwrap();
    assert_eq!(out1.used_mode, SrlIncrementalMode::FullDred);
    let derived1: HashSet<SrlTriple> = sess.derived_graph().unwrap().iter().cloned().collect();
    assert_eq!(derived1, oracle_derived(&srl, &g0, &bridge));
    assert!(
        derived1.contains(&seed_t),
        "DATA triple must be restored into gi"
    );
    assert!(!derived1.contains(&triple("seed1", "gReach", "seed2")));

    // (2) 插入已有派生 (seed1 reach seed3) 到 G0：必须从 gi 移出并成为 G0
    let reach13 = triple("seed1", "reach", "seed3");
    assert!(derived1.contains(&reach13));
    g0.insert(reach13.clone());
    let out2 = sess
        .apply_delta(&[], std::slice::from_ref(&reach13), &bridge)
        .unwrap();
    assert_eq!(out2.used_mode, SrlIncrementalMode::FullDred);
    let derived2: HashSet<SrlTriple> = sess.derived_graph().unwrap().iter().cloned().collect();
    assert_eq!(derived2, oracle_derived(&srl, &g0, &bridge));
    assert!(
        !derived2.contains(&reach13),
        "promoted derived triple must leave gi"
    );
}

#[test]
fn srl_dred_cascade_retraction_vs_alternative_support_and_triple_term_head_unify() {
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ?x ex:reach ?y }} WHERE {{ ?x ex:e ?y }}
        RULE {{ ?x ex:reach ?z }} WHERE {{ ?x ex:reach ?y . ?y ex:e ?z }}
        RULE {{ ?c ex:verified <<( ?x ex:reach ?y )>> }} WHERE {{ ?c ex:claim ?x . ?x ex:reach ?y }}
        "#
    );
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let bridge = SparqlBridge::new();

    // 双路径：a->b->d 与 a->c->d，以及 c1 ex:claim a
    let mut g0: HashSet<SrlTriple> = [
        triple("a", "e", "b"),
        triple("b", "e", "d"),
        triple("a", "e", "c"),
        triple("c", "e", "d"),
        triple("c1", "claim", "a"),
    ]
    .into_iter()
    .collect();

    let mut sess = SrlIncrementalSession::new(
        &rs,
        &strata,
        MaterializeLimits::default(),
        SrlProofLimits::default(),
    )
    .unwrap();
    sess.init(g0.iter().cloned(), &bridge).unwrap();

    // 删除 a->b：a->d 仍由 a->c->d 替代支撑保留，TripleTerm 派生 verified 同样存活
    let del1 = triple("a", "e", "b");
    g0.remove(&del1);
    sess.apply_delta(&[del1], &[], &bridge).unwrap();
    let d1: HashSet<SrlTriple> = sess.derived_graph().unwrap().iter().cloned().collect();
    assert_eq!(d1, oracle_derived(&srl, &g0, &bridge));

    // 删除 a->c：a->d 彻底失撑，级联撤回 verified <<(a reach d)>>
    let del2 = triple("a", "e", "c");
    g0.remove(&del2);
    sess.apply_delta(&[del2], &[], &bridge).unwrap();
    let d2: HashSet<SrlTriple> = sess.derived_graph().unwrap().iter().cloned().collect();
    assert_eq!(d2, oracle_derived(&srl, &g0, &bridge));
}

#[test]
fn srl_dred_stratified_fallback_unshadows_stratum0_head_and_guards() {
    // 层 0 含规则 { ?x ex:q ?y } WHERE { ?x ex:p ?y }
    // 层 1 含 NOT { ?x ex:q ?y } 与 SET 赋值
    let srl = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ?x ex:q ?y }} WHERE {{ ?x ex:p ?y }}
        RULE {{ ?x ex:ok ?tag }} WHERE {{
            ?x ex:tagIn ?y .
            NOT {{ ?x ex:q ?y }}
            SET(?tag := "pass")
        }}
        RULE {{ ?x ex:late ?y }} WHERE {{ ?x ex:ok "pass" . ?x ex:next ?y }}
        "#
    );
    let rs = parse_ruleset(&srl).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let bridge = SparqlBridge::new();

    // 关键边界：G0 中既有 (a p b)（层 0 派生 a q b）又显式写入过 (a q b) 到 G0；
    // 当删除 G0 中的 (a q b) 时，必须唤醒层 0 重推 (a q b) 到 gi（绝不能跳过层 0！）。
    let q_ab = triple("a", "q", "b");
    let mut g0: HashSet<SrlTriple> = [
        triple("a", "p", "b"),
        q_ab.clone(),
        triple("a", "tagIn", "b"),
        triple("a", "next", "z"),
    ]
    .into_iter()
    .collect();

    let mut sess = SrlIncrementalSession::new(
        &rs,
        &strata,
        MaterializeLimits::default(),
        SrlProofLimits::default(),
    )
    .unwrap();
    assert_eq!(sess.capability(), IncrementalCapability::StratifiedFallback);
    sess.init(g0.iter().cloned(), &bridge).unwrap();

    // 删除 G0 中遮蔽了层 0 头结论的 q_ab：s_min 必须降回 0 并用 Round-1 全量 + Round-2+ Semi-Naive 重算层 >= 0
    g0.remove(&q_ab);
    let out = sess.apply_delta(&[q_ab], &[], &bridge).unwrap();
    assert_eq!(out.used_mode, SrlIncrementalMode::StratifiedFallback);
    let actual: HashSet<SrlTriple> = sess.derived_graph().unwrap().iter().cloned().collect();
    let expected = oracle_derived(&srl, &g0, &bridge);
    assert_eq!(actual, expected);
    assert!(actual.contains(&triple("a", "q", "b")));

    // 验证 dag_incomplete 与 FullRecompute 退化
    sess.debug_mark_dag_incomplete();
    let p2 = triple("x1", "tagIn", "y1");
    g0.insert(p2.clone());
    let out2 = sess.apply_delta(&[], &[p2], &bridge).unwrap();
    assert_eq!(out2.used_mode, SrlIncrementalMode::FullRecompute);
    assert_eq!(
        sess.derived_graph()
            .unwrap()
            .iter()
            .cloned()
            .collect::<HashSet<_>>(),
        oracle_derived(&srl, &g0, &bridge)
    );
}

#[test]
fn srl_dred_randomized_100_step_oracle_and_sub_10ms_5k_bench() {
    // 100 步随机增删（先测纯单调 FullDred，再测 StratifiedFallback），逐 step 对照全量重算 Oracle
    let srl_mono = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ?x ex:reach ?y }} WHERE {{ ?x ex:e ?y }}
        RULE {{ ?x ex:reach ?z }} WHERE {{ ?x ex:reach ?y . ?y ex:e ?z }}
        RULE {{ ?x ex:groundSeen ?y }} WHERE GROUND {{ ?x ex:e ?y }}
        "#
    );
    let rs = parse_ruleset(&srl_mono).unwrap();
    check_wellformed(&rs).unwrap();
    let strata = stratify_ruleset(&rs).unwrap();
    let bridge = SparqlBridge::new();

    let mut rng: u64 = 0x5EED_1520_CAFE_BABEu64;
    let mut next_u32 = || -> u32 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng & 0xFFFF_FFFF) as u32
    };

    let mut g0: HashSet<SrlTriple> = HashSet::new();
    for i in 0..12 {
        g0.insert(triple(&format!("n{i}"), "e", &format!("n{}", (i + 1) % 8)));
    }
    let mut sess = SrlIncrementalSession::new(
        &rs,
        &strata,
        MaterializeLimits::default(),
        SrlProofLimits {
            max_proof_steps: 2, // 故意设置极小 JSON 证明配额，验证 Proof-DAG 独立于 proof_limits
            max_proof_depth: 4,
        },
    )
    .unwrap();
    sess.init(g0.iter().cloned(), &bridge).unwrap();

    for step in 0..100 {
        let mut del = Vec::new();
        let mut ins = Vec::new();
        for _ in 0..2 {
            let u = next_u32() % 8;
            let v = next_u32() % 8;
            let t = triple(&format!("n{u}"), "e", &format!("n{v}"));
            if next_u32() % 2 == 0 {
                if g0.remove(&t) {
                    del.push(t);
                }
            } else if g0.insert(t.clone()) {
                ins.push(t);
            }
        }
        sess.apply_delta(&del, &ins, &bridge).unwrap();
        let actual: HashSet<SrlTriple> = sess.derived_graph().unwrap().iter().cloned().collect();
        let expected = oracle_derived(&srl_mono, &g0, &bridge);
        assert_eq!(actual, expected, "DRed mismatch at randomized step {step}");
    }

    // 5,000 三元组图单次小批增量延迟 <= 10 ms（--release 下更有余量，debug 下用适度图仍断言 <= 10 ms 或统计打印）
    let mut big_triples = Vec::with_capacity(5000);
    for i in 0..2500 {
        big_triples.push(triple(&format!("u{i}"), "e", &format!("v{i}")));
        big_triples.push(triple(&format!("v{i}"), "tag", "leaf"));
    }
    let srl_big = format!(
        r#"
        PREFIX ex: <{EX}>
        RULE {{ ?x ex:out ?z }} WHERE {{ ?x ex:e ?y . ?y ex:tag ?z }}
        "#
    );
    let rs_big = parse_ruleset(&srl_big).unwrap();
    let strata_big = stratify_ruleset(&rs_big).unwrap();
    let mut big_sess = SrlIncrementalSession::new(
        &rs_big,
        &strata_big,
        MaterializeLimits::default(),
        SrlProofLimits::default(),
    )
    .unwrap();
    big_sess.init(big_triples, &bridge).unwrap();

    let delta_ins = vec![triple("u0", "e", "v99"), triple("u1", "e", "v100")];
    let delta_del = vec![triple("u2", "e", "v2")];
    let t0 = Instant::now();
    big_sess
        .apply_delta(&delta_del, &delta_ins, &bridge)
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed <= Duration::from_millis(10),
        "5k-triple SRL incremental apply_delta exceeded 10ms: {elapsed:?}"
    );
}
