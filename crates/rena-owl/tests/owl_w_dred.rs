//! 批 W（Debt #18 清偿轮）行为锁：派生标记位·会话侧表（ADR-W1）+ 删除级联
//! DRed 简化版（ADR-W2 重算+双向差分）+ 纯插入增量半朴素（ADR-W3）。
//!
//! OWL-068~077；随机操作序列对拍（OWL-071）= 计划书 M1 矩阵的常驻化形态
//! （增量会话终图 ≡ 全量重算终图，3 seed × 100 op）。
//!
//! v1 病灶（materialization.rs 头注）：base = committed 全量含历史派生 ⇒ 单调
//! 累积（删除不级联）——本文件钉扎翻转后语义防静默漂移；重启残余（ADR-W4-1）
//! 以 OWL-074 钉扎现状口径（已知限非回归）。

use rena_owl::engine::read_all_quads;
use rena_owl::error::ReasonerError;
use rena_owl::materialization::{MaterializeMode, ReasonerSession};
use rena_owl::rule::{cnn, neg, pos, v, vocab, Rule, RuleHead};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashSet;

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

/// scm-sco（subClassOf 传递）+ cax-sco（实例跨类扩散）最小规则对
///（rematerialize.rs 同款——钉扎对象是会话级删除级联/增量语义而非规则库内容）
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
            head: RuleHead::Triples(vec![atom_r(v("c1"), sco.clone(), v("c3"))]),
        },
        Rule {
            id: "cax-sco",
            spec_id: "cax-sco",
            body: vec![
                pos(v("x"), ty.clone(), v("c1")),
                pos(v("c1"), sco.clone(), v("c2")),
            ],
            head: RuleHead::Triples(vec![atom_r(v("x"), ty, v("c2"))]),
        },
    ]
}

fn atom_r(
    s: rena_owl::rule::RuleTerm,
    p: rena_owl::rule::RuleTerm,
    o: rena_owl::rule::RuleTerm,
) -> rena_owl::rule::TripleAtom {
    rena_owl::rule::atom(s, p, o)
}

/// 会话 + 单事务应用一次 (del, ins)（模拟 PostWriteHook 调用序：
/// remove → insert → on_write → commit，update.rs L171-179 逐字）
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

/// 同上但不 commit（drop = 回滚；漂移哨兵测试用）
fn apply_rollback<D: Dataset>(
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
    drop(tx); // 不 commit = 回滚
    Ok(())
}

fn graph<D: Dataset>(ds: &D) -> HashSet<Quad> {
    let g = ds.default_graph().expect("default_graph");
    read_all_quads(&g).into_iter().collect()
}

fn session<'d>(ds: &'d MemoryDataset, rules: Vec<Rule>) -> ReasonerSession<'d, MemoryDataset> {
    ReasonerSession::new_custom(ds, MaterializeMode::Eager, "t", rules, Default::default())
        .expect("session")
}

fn limits(max_derived: u64) -> rena_owl::engine::MaterializeLimits {
    rena_owl::engine::MaterializeLimits {
        max_derived_triples: max_derived,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    }
}

// 覆盖：测试设计批 W 段 OWL-068（ADR-W2 删除级联——重算+差分路径）
#[test]
fn owl_068_delete_cascades_sco_chain() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(
        &mut s,
        &ds,
        &[],
        &[t_sco("A", "B"), t_sco("B", "C"), t_type("a", "A")],
    )
    .expect("write1");
    // 派生：A⊆C（scm-sco）+ a type B + a type C（cax-sco）
    let g = graph(&ds);
    assert!(g.contains(&t_type("a", "C")), "写前派生可见");
    assert!(s.is_derived(&t_type("a", "C")) && s.is_derived(&t_type("a", "B")));
    assert!(!s.is_derived(&t_type("a", "A")) && !s.is_derived(&t_sco("A", "B")));
    // 删前提 A⊆B：全部无支撑派生级联回收（v1 单调累积病灶消除）
    let stats = {
        let mut tx = ds.begin_write().expect("tx");
        tx.remove(&t_sco("A", "B")).expect("remove");
        s.on_write(&mut *tx, &[t_sco("A", "B")], &[])
            .expect("on_write");
        tx.commit().expect("commit");
        s.last_stats().expect("stats")
    };
    let g = graph(&ds);
    assert_eq!(g, HashSet::from([t_sco("B", "C"), t_type("a", "A")]));
    assert_eq!(
        stats.retracted, 3,
        "三条旧派生级联回收（A⊆C/a type B/a type C）"
    );
    assert!(!s.is_derived(&t_type("a", "C")), "侧表同步翻转");
}

// 覆盖：测试设计批 W 段 OWL-069（ADR-W1 标记位 + ins∩D 转断言）
#[test]
fn owl_069_asserted_derived_distinction_and_transfer() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(&mut s, &ds, &[], &[t_sco("A", "B"), t_type("a", "A")]).expect("write1");
    assert!(s.is_derived(&t_type("a", "B")));
    // 用户断言已派生事实（纯插入增量路径）→ 转断言：侧表剔除
    apply(&mut s, &ds, &[], &[t_type("a", "B")]).expect("write2");
    assert!(
        !s.is_derived(&t_type("a", "B")),
        "ins ∩ D_old 转断言（ADR-W3 侧表剔除——防后续重算误剔除断言）"
    );
    // 删前提后该事实作为断言存活（不再随级联消失）
    apply(&mut s, &ds, &[t_sco("A", "B")], &[]).expect("write3");
    let g = graph(&ds);
    assert!(
        g.contains(&t_type("a", "B")),
        "断言化后存活（v1 会误级联回收）"
    );
    assert!(!s.is_derived(&t_type("a", "B")));
}

// 覆盖：测试设计批 W 段 OWL-070（ADR-W2——用户删可派生事实复活）
#[test]
fn owl_070_delete_derivable_fact_resurrects() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(&mut s, &ds, &[], &[t_sco("A", "B"), t_type("a", "A")]).expect("write1");
    // 用户删派生四元组（前提仍在）→ 重插入（entailment 单调性，Jena 同口径）
    apply(&mut s, &ds, &[t_type("a", "B")], &[]).expect("write2");
    let g = graph(&ds);
    assert!(g.contains(&t_type("a", "B")), "可派生事实删除后复活");
    assert!(s.is_derived(&t_type("a", "B")), "复活形态 = 派生（非断言）");
}

// 覆盖：测试设计批 W 段 OWL-071（M1 矩阵常驻化：随机操作序列对拍）
#[test]
fn owl_071_random_op_sequence_parity() {
    for seed in [0xC0FFE, 20260824, 987654321u64] {
        let ds = MemoryDataset::new(1);
        let mut s = session(&ds, sco_rules());
        // 镜像断言集（oracle 输入）：只记用户断言面（对派生的删除 = 复活 no-op）
        let mut asserted: HashSet<Quad> = HashSet::new();
        let mut rng = Lcg::new(seed);
        let classes: Vec<String> = (0..8).map(|i| format!("C{i}")).collect();
        let insts: Vec<String> = (0..4).map(|i| format!("x{i}")).collect();
        for _ in 0..100 {
            let r = rng.next_u64();
            let derived_now: Vec<Quad> = s.derived_quads().cloned().collect();
            match r % 5 {
                // 0/1：插入随机 sco 边
                0 | 1 => {
                    let q = t_sco(
                        &classes[(r >> 8) as usize % classes.len()],
                        &classes[(r >> 16) as usize % classes.len()],
                    );
                    apply(&mut s, &ds, &[], std::slice::from_ref(&q)).expect("apply ins");
                    asserted.insert(q);
                }
                // 2：插入随机 type
                2 => {
                    let q = t_type(
                        &insts[(r >> 8) as usize % insts.len()],
                        &classes[(r >> 16) as usize % classes.len()],
                    );
                    apply(&mut s, &ds, &[], std::slice::from_ref(&q)).expect("apply ins");
                    asserted.insert(q);
                }
                // 3：删除断言面随机成员
                3 => {
                    let asserted_now: Vec<Quad> = asserted.iter().cloned().collect();
                    if let Some(q) = pick(&mut rng, &asserted_now) {
                        apply(&mut s, &ds, std::slice::from_ref(&q), &[]).expect("apply del");
                        asserted.remove(&q);
                    }
                }
                // 4：删除派生面随机成员（复活 no-op——路径覆盖 spice）
                _ => {
                    if let Some(q) = pick(&mut rng, &derived_now) {
                        apply(&mut s, &ds, std::slice::from_ref(&q), &[])
                            .expect("apply del-derived");
                    }
                }
            }
        }
        // Oracle：全新会话 + 终态断言集一次性全量物化
        let ds2 = MemoryDataset::new(1);
        {
            let mut tx = ds2.begin_write().expect("tx");
            for q in &asserted {
                tx.insert(q).expect("insert");
            }
            tx.commit().expect("commit");
        }
        let mut oracle = session(&ds2, sco_rules());
        apply(&mut oracle, &ds2, &[], &[]).expect("oracle sync");
        let expected = graph(&ds2);
        let actual = graph(&ds);
        assert_eq!(
            actual, expected,
            "seed {seed:#x}：增量会话终图 ≢ 全量重算终图（M1 对拍破坏）"
        );
        // 侧表终态 ≡ 闭包 ∖ 断言面
        let derived_expect: HashSet<Quad> = expected.difference(&asserted).cloned().collect();
        let derived_actual: HashSet<Quad> = s.derived_quads().cloned().collect();
        assert_eq!(
            derived_actual, derived_expect,
            "seed {seed:#x}：侧表终态漂移"
        );
    }
}

fn pick(rng: &mut Lcg, set: &[Quad]) -> Option<Quad> {
    if set.is_empty() {
        return None;
    }
    let idx = (rng.next_u64() as usize) % set.len();
    set.get(idx).cloned()
}

/// 确定性 LCG（零依赖；fuzz_mutation.rs 同型纪律）
struct Lcg(u64);
impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
}

// 覆盖：测试设计批 W 段 OWL-072（ADR-W3 门条件②——Neg 规则集双向回退全量）
#[test]
fn owl_072_neg_ruleset_falls_back_both_directions() {
    // P(x) :- A(x), NOT Q(x) —— 插入 Q 回撤 P（非单调）；删 Q 复派 P
    let rules = vec![Rule {
        id: "r-neg",
        spec_id: "r-neg",
        body: vec![
            pos(v("x"), cnn(&format!("{EX}inA")), cnn(&format!("{EX}yes"))),
            neg(v("x"), cnn(&format!("{EX}inQ")), cnn(&format!("{EX}yes"))),
        ],
        head: RuleHead::Triples(vec![atom_r(
            v("x"),
            cnn(&format!("{EX}hasFlag")),
            cnn(&format!("{EX}yes")),
        )]),
    }];
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, rules);
    apply(&mut s, &ds, &[], &[t("x1", nn("inA"), "yes")]).expect("write1");
    let g = graph(&ds);
    assert!(
        g.contains(&t("x1", nn("hasFlag"), "yes")),
        "Neg 规则首写派生"
    );
    // 插入 Q(x1)：Neg 失效 → P 回撤（增量门 has_neg=false 拦截，重算路径）
    apply(&mut s, &ds, &[], &[t("x1", nn("inQ"), "yes")]).expect("write2");
    let g = graph(&ds);
    assert!(
        !g.contains(&t("x1", nn("hasFlag"), "yes")),
        "插入使 Neg 失效 → 派生回撤（v1 会单调残留）"
    );
    // 删 Q：P 复派（删除使 Neg 重新成立）
    apply(&mut s, &ds, &[t("x1", nn("inQ"), "yes")], &[]).expect("write3");
    let g = graph(&ds);
    assert!(g.contains(&t("x1", nn("hasFlag"), "yes")), "删 Q → P 复派");
}

// 覆盖：测试设计批 W 段 OWL-073（ADR-W2/W3——Lazy pending 双集累积追平）
#[test]
fn owl_073_lazy_pending_accumulation() {
    let ops: Vec<(Vec<Quad>, Vec<Quad>)> = vec![
        (vec![], vec![t_sco("A", "B"), t_type("a", "A")]),
        (vec![t_sco("A", "B")], vec![]), // 未提交前的插入又被删（合成：ins 剔除）
        (vec![], vec![t_type("a", "A2")]),
    ];
    // Lazy：pending 合成后追平
    let ds_l = MemoryDataset::new(1);
    let mut s_l = ReasonerSession::new_custom(
        &ds_l,
        MaterializeMode::Lazy,
        "t",
        sco_rules(),
        Default::default(),
    )
    .expect("session");
    for (del, ins) in ops.iter() {
        apply(&mut s_l, &ds_l, del, ins).expect("lazy op");
        assert!(s_l.is_dirty());
    }
    s_l.catch_up().expect("catch_up");
    assert!(!s_l.is_dirty());
    // Eager 对照：同操作序列逐写同步
    let ds_e = MemoryDataset::new(1);
    let mut s_e = session(&ds_e, sco_rules());
    for (del, ins) in ops.iter() {
        apply(&mut s_e, &ds_e, del, ins).expect("eager op");
    }
    assert_eq!(
        graph(&ds_l),
        graph(&ds_e),
        "Lazy 追平 ≡ Eager 逐写（A⊆B 已删 ⇒ 无派生）"
    );
    assert_eq!(
        graph(&ds_l),
        HashSet::from([t_type("a", "A"), t_type("a", "A2")])
    );
}

// 覆盖：测试设计批 W 段 OWL-074（ADR-W4-1 重启残余——已知限钉扎现状口径）
#[test]
fn owl_074_restart_residual_pins_v1_semantics_for_pre_restart_derived() {
    let ds = MemoryDataset::new(1);
    {
        let mut s = session(&ds, sco_rules());
        apply(&mut s, &ds, &[], &[t_sco("A", "B"), t_type("a", "A")]).expect("write1");
    } // drop = 模拟进程重启（侧表丢失，派生已 committed）
    let mut s2 = session(&ds, sco_rules());
    assert!(
        !s2.is_derived(&t_type("a", "B")),
        "重启后侧表空（ADR-W4-1 残余：跨会话标记持久化归 v2 证明链落盘）"
    );
    // 删前提：pre-restart 派生被当断言 → 存活（v1 语义在重启面上的已知限）
    apply(&mut s2, &ds, &[t_sco("A", "B")], &[]).expect("write2");
    let g = graph(&ds);
    assert!(
        g.contains(&t_type("a", "B")),
        "重启残余：pre-restart 派生按断言存活（钉扎现状口径防静默漂移）"
    );
}

// 覆盖：测试设计批 W 段 OWL-075（ADR-W3 配额基线跨写延续 + 增量路径熔断原子性）
#[test]
fn owl_075_incremental_quota_and_atomicity() {
    let ds = MemoryDataset::new(1);
    let mut s =
        ReasonerSession::new_custom(&ds, MaterializeMode::Eager, "t", sco_rules(), limits(10))
            .expect("session");
    // 链 A⊆B⊆C⊆D + a type A ⇒ 派生 6（A⊆C/A⊆D/B⊆D + a type B/C/D）
    apply(
        &mut s,
        &ds,
        &[],
        &[
            t_sco("A", "B"),
            t_sco("B", "C"),
            t_sco("C", "D"),
            t_type("a", "A"),
        ],
    )
    .expect("write1");
    assert_eq!(s.last_stats().unwrap().derived_new, 6);
    // 纯插入 b type A（增量路径）：+3 派生（b type B/C/D）⇒ 9 ≤ 10 放行
    apply(&mut s, &ds, &[], &[t_type("b", "A")]).expect("write2");
    assert_eq!(s.last_stats().unwrap().derived_new, 3);
    assert_eq!(s.last_stats().unwrap().retracted, 0, "增量路径恒 0");
    assert!(graph(&ds).contains(&t_type("b", "D")));
    // 纯插入 c type A：+3 ⇒ 12 > 10 ⇒ 增量路径轮内熔断 + 整操作回滚
    let mut tx = ds.begin_write().expect("tx");
    tx.insert(&t_type("c", "A")).expect("insert");
    let err = s
        .on_write(&mut *tx, &[], &[t_type("c", "A")])
        .expect_err("增量配额熔断");
    assert!(
        matches!(err, ReasonerError::QuotaExceeded { .. }),
        "增量路径配额语义（基线跨写延续）：{err:?}"
    );
    drop(tx); // 回滚
              // 熔断操作原子回滚
    let g = graph(&ds);
    assert!(
        !g.contains(&t_type("c", "A")),
        "熔断操作原子回滚（INT-016 同型）"
    );
    assert!(g.contains(&t_type("b", "D")), "既有状态不受失败操作影响");
    // 状态未残留：后续合法操作正常（E⊆F 两端均无邻边 ⇒ 0 新派生）
    apply(&mut s, &ds, &[], &[t_sco("E", "F")]).expect("零派生插入应放行");
    assert_eq!(s.last_stats().unwrap().derived_new, 0);
}

// 覆盖：测试设计批 W 段 OWL-076（ADR-W2——del+ins 同事务混合：链重定向）
#[test]
fn owl_076_mixed_delete_insert_same_tx() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(
        &mut s,
        &ds,
        &[],
        &[t_sco("A", "B"), t_sco("B", "C"), t_type("a", "A")],
    )
    .expect("write1");
    // 同事务：删 A⊆B + 插 A⊆B2（B2 无下游）⇒ 三条旧派生回收、a type B2 新派生
    apply(&mut s, &ds, &[t_sco("A", "B")], &[t_sco("A", "B2")]).expect("write2");
    assert_eq!(
        graph(&ds),
        HashSet::from([
            t_sco("B", "C"),
            t_type("a", "A"),
            t_sco("A", "B2"),
            t_type("a", "B2"), // cax-sco：a type A ∧ A⊆B2（断言）⇒ a type B2
        ]),
        "链重定向后旧派生净回收、新链派生就位"
    );
    let stats = s.last_stats().unwrap();
    assert_eq!(stats.retracted, 3);
    assert_eq!(stats.derived_new, 1);
}

// 覆盖：测试设计批 W 段 OWL-077（ADR-W4-3 漂移哨兵——回滚自愈）
#[test]
fn owl_077_rollback_sentinel_self_heal() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    let base = [t_sco("A", "B"), t_type("a", "A")];
    // 回滚写：session 已 mutate（synced/侧表）但 committed 不变 ⇒ 漂移
    apply_rollback(&mut s, &ds, &[], &base).expect("rollback write");
    assert!(s.is_derived(&t_type("a", "B")), "侧表已记（tx 未提交）");
    assert!(
        !graph(&ds).contains(&t_type("a", "B")),
        "回滚后图不可见（INT-015）"
    );
    // 下一写：committed 规模 ≠ synced_size 投影 ⇒ 哨兵触发重算路径自愈
    apply(&mut s, &ds, &[], &base).expect("heal write");
    let g = graph(&ds);
    assert!(g.contains(&t_type("a", "B")), "重算路径自愈后派生可见");
    assert!(s.is_derived(&t_type("a", "B")));
    assert_eq!(
        g,
        HashSet::from([t_sco("A", "B"), t_type("a", "A"), t_type("a", "B")]),
        "自愈后图 = 完整闭包"
    );
}

// —— 批 X 段（ADR-X1/X2，Debt #72/#73 清偿）——

// 覆盖：测试设计批 X 段 OWL-078（ADR-X2——纯删除增量路径：中段断链 + stats 口径）
#[test]
fn owl_078_delete_incremental_mid_chain_break() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(
        &mut s,
        &ds,
        &[],
        &[t_sco("A", "B"), t_sco("B", "C"), t_type("a", "A")],
    )
    .expect("write1");
    // D_old = {A⊆C, a type B, a type C}
    // 删中段边 B⊆C（纯删除 → 增量路径）：OD = {B⊆C, A⊆C, a type C}；
    // D'' 存活 a type B（其推导 (a type A, A⊆B) 无 B⊆C 参与）→ R = ∅
    apply(&mut s, &ds, &[t_sco("B", "C")], &[]).expect("write2");
    assert_eq!(
        graph(&ds),
        HashSet::from([t_sco("A", "B"), t_type("a", "A"), t_type("a", "B")]),
        "中段断链：a type B 存活、A⊆C/a type C 级联回收"
    );
    let stats = s.last_stats().unwrap();
    assert_eq!(stats.retracted, 2, "A⊆C + a type C 级联回收");
    assert_eq!(stats.derived_new, 0, "重推导面 R = ∅（存活推导无新面）");
    assert!(s.is_derived(&t_type("a", "B")));
    assert!(!s.is_derived(&t_type("a", "C")));
}

// 覆盖：测试设计批 X 段 OWL-079（ADR-X2——增量路径删可派生事实复活）
#[test]
fn owl_079_delete_incremental_resurrects() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(&mut s, &ds, &[], &[t_sco("A", "B"), t_type("a", "A")]).expect("write1");
    // 纯删派生四元组（增量路径）：OD_rem 移除 → phase ④ naive 重推导复活
    apply(&mut s, &ds, &[t_type("a", "B")], &[]).expect("write2");
    let g = graph(&ds);
    assert!(
        g.contains(&t_type("a", "B")),
        "可派生事实删除后复活（增量路径）"
    );
    assert!(s.is_derived(&t_type("a", "B")));
    assert_eq!(s.last_stats().unwrap().retracted, 0);
    assert_eq!(s.last_stats().unwrap().derived_new, 1, "R = 复活面 1 条");
}

// 覆盖：测试设计批 X 段 OWL-080（ADR-X2——断言∧可派生：删除前提后转派生存活）
#[test]
fn owl_080_delete_incremental_asserted_survives() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(&mut s, &ds, &[], &[t_sco("A", "B"), t_type("a", "A")]).expect("write1");
    apply(&mut s, &ds, &[], &[t_type("a", "B")]).expect("write2（转断言）");
    assert!(!s.is_derived(&t_type("a", "B")));
    // 纯删前提（增量路径）：a type B 已断言化——asserted' 含之 ⇒ OD_rem 排除 ⇒ 存活
    apply(&mut s, &ds, &[t_sco("A", "B")], &[]).expect("write3");
    let g = graph(&ds);
    assert!(g.contains(&t_type("a", "B")), "断言化事实不随前提删除级联");
    assert!(!s.is_derived(&t_type("a", "B")));
    assert_eq!(s.last_stats().unwrap().retracted, 0);
}

// 覆盖：测试设计批 X 段 OWL-081（ADR-X1——DerivedState 导出/恢复协议三面）
#[test]
fn owl_081_derived_state_export_restore() {
    let ds = MemoryDataset::new(1);
    let state = {
        let mut s = session(&ds, sco_rules());
        apply(&mut s, &ds, &[], &[t_sco("A", "B"), t_type("a", "A")]).expect("write1");
        s.export_derived_state()
    }; // drop = 模拟进程重启
       // ①恢复后删除级联对 pre-restart 派生成立（OWL-074 场景翻转）
    let mut s2 = session(&ds, sco_rules());
    let kept = s2.restore_derived_state(state).expect("restore");
    assert_eq!(kept, 1);
    assert!(s2.is_derived(&t_type("a", "B")), "恢复侧表");
    apply(&mut s2, &ds, &[t_sco("A", "B")], &[]).expect("write2");
    let g = graph(&ds);
    assert!(
        !g.contains(&t_type("a", "B")),
        "恢复后删前提级联回收 pre-restart 派生（Debt #72 清偿面）"
    );
    // ②规模失配 fail-closed：图已变 ⇒ 恢复拒绝
    let state3 = s2.export_derived_state();
    let mut s3 = session(&ds, sco_rules());
    {
        let mut tx = ds.begin_write().expect("tx");
        tx.insert(&t_sco("X", "Y")).expect("insert");
        tx.commit().expect("commit");
    }
    assert!(
        s3.restore_derived_state(state3).is_err(),
        "图规模 ≠ 状态投影 ⇒ Err（须全量重同步）"
    );
    // ③stale 条目防御性剔除：条目 ∖ committed 被裁（kept < 输入条数）
    let mut stale = s3.export_derived_state();
    stale.derived.insert(t_type("ghost", "B"));
    let mut s4 = session(&ds, sco_rules());
    // 修 committed_size 对齐当前图（stale 面单独验证——规模面②已测）
    let g = ds.default_graph().expect("g");
    stale.committed_size = read_all_quads(&g).len();
    let kept = s4.restore_derived_state(stale).expect("restore stale");
    assert_eq!(kept, 0, "stale 条目（图上不存在）被剔除");
    assert!(!s4.is_derived(&t_type("ghost", "B")));
}

// 覆盖：测试设计批 X 段 OWL-082（ADR-X2——无规则头谓语删除：affected 空）
#[test]
fn owl_082_delete_unrelated_predicate_smoke() {
    let ds = MemoryDataset::new(1);
    let mut s = session(&ds, sco_rules());
    apply(
        &mut s,
        &ds,
        &[],
        &[t_sco("A", "B"), t_type("a", "A"), t("x", nn("note"), "y")],
    )
    .expect("write1");
    apply(&mut s, &ds, &[t("x", nn("note"), "y")], &[]).expect("write2");
    let g = graph(&ds);
    assert!(
        !g.contains(&t("x", nn("note"), "y")),
        "无关谓语事实删除生效"
    );
    assert!(g.contains(&t_type("a", "B")), "闭包面零扰动");
    let stats = s.last_stats().unwrap();
    assert_eq!(stats.retracted, 0);
    assert_eq!(stats.derived_new, 0);
}

#[test]
fn owl_i152_id_fact_store_hot_facts_cow_dt_eq_and_h5_scan_error() {
    use rena_owl::engine::{
        try_read_all_quads, DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec,
    };
    use rena_owl::id_fact_store::HotIdFacts;
    use rena_owl::rule::RlConfig;
    use rena_rdf::term::Literal;
    use rena_storage::{Graph, StorageError};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // 1) OnceLock 规则缓存双引擎等价（BuiltinOwlRl 默认配置 + BuiltinRdfs + BuiltinOwlEl）
    let mut e1 = DatalogEngine::default();
    let mut e2 = DatalogEngine::default();
    let r1 = e1
        .register_ruleset(RulesetSpec::BuiltinOwlRl(RlConfig::default()))
        .unwrap();
    let r2 = e2
        .register_ruleset(RulesetSpec::BuiltinOwlRl(RlConfig::default()))
        .unwrap();
    let r_rdfs = e1.register_ruleset(RulesetSpec::BuiltinRdfs).unwrap();
    let r_el = e1.register_ruleset(RulesetSpec::BuiltinOwlEl).unwrap();
    assert_eq!(
        e1.get_ruleset(r1).unwrap().rules().len(),
        e2.get_ruleset(r2).unwrap().rules().len()
    );
    assert!(!e1.get_ruleset(r_rdfs).unwrap().rules().is_empty());
    assert!(!e1.get_ruleset(r_el).unwrap().rules().is_empty());

    // 2) 非规范化 "01"^^xsd:integer 与规范化 "1"^^xsd:integer dt-eq 同值推理与增量删除一致
    let xsd_int = vocab::nn("http://www.w3.org/2001/XMLSchema#integer");
    let ds = MemoryDataset::new(1);
    let mut s = ReasonerSession::new_owl_rl(
        &ds,
        MaterializeMode::Eager,
        RlConfig::default(),
        MaterializeLimits::default(),
    )
    .unwrap();
    let q_p_sub = t("age", vocab::nn(vocab::RDFS_SUBPROPERTYOF), "val");
    let q_lit_01 = Quad::triple(
        Term::NamedNode(nn("p1")),
        nn("age"),
        Term::Literal(Literal {
            lexical: "01".to_string(),
            datatype: Some(xsd_int.clone()),
            lang: None,
            dir: None,
        }),
    );
    let q_lit_1 = Quad::triple(
        Term::NamedNode(nn("p2")),
        nn("val"),
        Term::Literal(Literal {
            lexical: "1".to_string(),
            datatype: Some(xsd_int),
            lang: None,
            dir: None,
        }),
    );
    apply(
        &mut s,
        &ds,
        &[],
        &[q_p_sub.clone(), q_lit_01.clone(), q_lit_1.clone()],
    )
    .expect("owl-rl write1");
    let snap1: Arc<HotIdFacts> = s.hot_id_facts().expect("warm HotIdFacts after sync");
    let ds1 = s.export_derived_state_arc();
    let len1 = snap1.len();
    let dt_eq_same_as = Quad::triple(
        q_lit_01.o.clone(),
        vocab::nn(vocab::OWL_SAMEAS),
        q_lit_1.o.clone(),
    );
    assert!(
        s.is_derived(&dt_eq_same_as),
        "non-canonical '01'^^xsd:integer and '1'^^xsd:integer must satisfy dt-eq under OwlRl"
    );
    let ng_quad = Quad {
        g: Some(nn("auditGraph")),
        s: Term::NamedNode(nn("evt1")),
        p: nn("tag"),
        o: Term::NamedNode(nn("ok")),
    };
    let next_hot = snap1.with_delta(&[], std::slice::from_ref(&ng_quad));
    assert_eq!(snap1.len(), len1, "CoW 原快照不可变");
    assert_eq!(next_hot.len(), len1 + 1, "CoW 新快照包含命名图");
    assert_eq!(ds1.committed_size, len1);

    // 删除前提 q_p_sub -> p1 age 派生到 val 撤销，但 owl:sameAs（若有 dt-eq/owl:sameAs 等价规则）仍保持一致
    apply(&mut s, &ds, &[q_p_sub], &[]).expect("owl-rl delete");
    let derived_after_del = s
        .derived_quads()
        .filter(|q| q.s == Term::NamedNode(nn("p1")) && q.p == nn("val"))
        .count();
    assert_eq!(derived_after_del, 0);

    // 3) 多步失败时原 HotIdFacts / DerivedState 不可被污染
    let ds_cow = MemoryDataset::new(1);
    let mut s_cow =
        ReasonerSession::new_custom(&ds_cow, MaterializeMode::Eager, "t", sco_rules(), limits(3))
            .unwrap();
    apply(
        &mut s_cow,
        &ds_cow,
        &[],
        &[t_sco("A", "B"), t_type("x", "A")],
    )
    .unwrap();
    let saved_hot = s_cow.hot_id_facts().unwrap();
    let saved_state = s_cow.export_derived_state_arc();
    let saved_len = saved_hot.len();
    let mut tx_fail = ds_cow.begin_write().unwrap();
    for q in &[t_sco("B", "C"), t_sco("C", "D"), t_type("y", "A")] {
        tx_fail.insert(q).unwrap();
    }
    let err = s_cow
        .on_write(
            &mut *tx_fail,
            &[],
            &[t_sco("B", "C"), t_sco("C", "D"), t_type("y", "A")],
        )
        .expect_err("quota fail");
    assert!(matches!(err, ReasonerError::QuotaExceeded { .. }));
    drop(tx_fail);
    assert_eq!(saved_hot.len(), saved_len, "已提交快照不被失败操作原地篡改");
    assert_eq!(saved_state.committed_size, saved_len);

    // 4) H5 try_read_all_quads 扫描坏块错误透传
    struct FaultyGraph {
        tripped: AtomicBool,
    }
    impl Graph for FaultyGraph {
        fn quads(
            &self,
            _s: Option<&Term>,
            _p: Option<&NamedNode>,
            _o: Option<&Term>,
        ) -> Box<dyn Iterator<Item = Quad> + '_> {
            self.tripped.store(true, Ordering::SeqCst);
            Box::new(std::iter::empty())
        }
        fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
            Box::new(std::iter::empty())
        }
        fn len(&self) -> usize {
            0
        }
        fn take_scan_error(&self) -> Option<StorageError> {
            if self.tripped.load(Ordering::SeqCst) {
                Some(StorageError::Io(std::io::Error::other(
                    "simulated cold dict failure",
                )))
            } else {
                None
            }
        }
    }
    let fg = FaultyGraph {
        tripped: AtomicBool::new(false),
    };
    let err = try_read_all_quads(&fg).expect_err("H5 scan error must surface");
    assert!(matches!(err, ReasonerError::Storage(_)));
}
