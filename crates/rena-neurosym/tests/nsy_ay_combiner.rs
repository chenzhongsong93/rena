//! 批 AY（模式 A 候选流 PoC，ADR-AY1/AY2）：t-norm 组合器语义锁 + score ×
//! BGP join 行为锁。NSY-018~020 + SPQ-212~213。

use rena_neurosym::combiner::{truncate_by_score, ScoreBudget, ScoreCombiner};

// ---------------------------------------------------------------------------
// NSY-018：t-norm 公理面——交换/幺元/零元/值域（三组合器逐一）
// ---------------------------------------------------------------------------
#[test]
fn nsy018_tnorm_axioms() {
    for combiner in [
        ScoreCombiner::Product,
        ScoreCombiner::Min,
        ScoreCombiner::Lukasiewicz,
    ] {
        // 幺元：x ⊤ 1 = x
        for x in [0.0, 0.25, 0.5, 0.9, 1.0] {
            assert!(
                (combiner.conjunct(x, 1.0) - x).abs() < 1e-12,
                "{combiner:?} 幺元 {x}"
            );
            assert!((combiner.conjunct(1.0, x) - x).abs() < 1e-12);
        }
        // 交换律
        assert!((combiner.conjunct(0.3, 0.7) - combiner.conjunct(0.7, 0.3)).abs() < 1e-12);
        // 结合律（抽样）
        let l = combiner.conjunct(combiner.conjunct(0.4, 0.6), 0.8);
        let r = combiner.conjunct(0.4, combiner.conjunct(0.6, 0.8));
        assert!((l - r).abs() < 1e-12, "{combiner:?} 结合律");
        // 单调性（a ≤ b ⇒ a⊤c ≤ b⊤c 抽样）
        assert!(combiner.conjunct(0.2, 0.5) <= combiner.conjunct(0.6, 0.5) + 1e-12);
        // 值域 [0,1]
        for (a, b) in [(0.0, 0.0), (1.0, 1.0), (0.5, 0.5), (1.4, -0.2)] {
            let v = combiner.conjunct(a, b);
            assert!((0.0..=1.0).contains(&v), "{combiner:?} 值域 {v}");
        }
    }
    // 特征值逐组合器（三态可分辨——选型依据）
    assert!((ScoreCombiner::Product.conjunct(0.5, 0.5) - 0.25).abs() < 1e-12);
    assert!((ScoreCombiner::Min.conjunct(0.5, 0.7) - 0.5).abs() < 1e-12);
    assert!((ScoreCombiner::Lukasiewicz.conjunct(0.5, 0.5) - 0.0).abs() < 1e-12);
    assert!((ScoreCombiner::Lukasiewicz.conjunct(0.9, 0.8) - 0.7).abs() < 1e-12);
}

// ---------------------------------------------------------------------------
// NSY-019：折叠聚合与 beam 截断——fold 幺元链 + 截断降序 + truncated 标记
// ---------------------------------------------------------------------------
#[test]
fn nsy019_fold_and_beam_truncation() {
    // fold：空 = 1（幺元）；单元素 = 自身；链式 = 逐对合取
    for combiner in [
        ScoreCombiner::Product,
        ScoreCombiner::Min,
        ScoreCombiner::Lukasiewicz,
    ] {
        assert_eq!(combiner.fold(&[]), 1.0);
        assert!((combiner.fold(&[0.6]) - 0.6).abs() < 1e-12);
        let chained = combiner.fold(&[0.6, 0.8, 1.0]);
        let pairwise = combiner.conjunct(combiner.conjunct(0.6, 0.8), 1.0);
        assert!((chained - pairwise).abs() < 1e-12);
    }
    // beam 截断：预算内零截断 + 降序
    let scores = vec![0.3, 0.9, 0.5];
    let (idx, trunc) = truncate_by_score(&scores, &ScoreBudget { max_candidates: 5 });
    assert!(!trunc);
    assert_eq!(idx, vec![1, 2, 0], "降序索引");
    // 超限截断 top-k + 标记
    let big: Vec<f64> = (0..100).map(|i| (i % 7) as f64 / 7.0).collect();
    let (idx, trunc) = truncate_by_score(&big, &ScoreBudget { max_candidates: 10 });
    assert!(trunc, "truncated 标记");
    assert_eq!(idx.len(), 10);
    // 截断保留的是 top-k（全库最大值 6/7 必在）
    assert!(idx.iter().any(|&i| big[i] > 0.85), "top-k 保留高分");
    // 降序不变式
    for w in idx.windows(2) {
        assert!(big[w[0]] >= big[w[1]]);
    }
}

// ---------------------------------------------------------------------------
// NSY-020：组合器选型语义——Product 可微连续 / Min 保底保守 / Łuka 严格归零
//（CQD 选 Product 的工程理由锁——差异化行为）
// ---------------------------------------------------------------------------
#[test]
fn nsy020_combiner_selection_semantics() {
    // 弱证据累积：两 0.6 分证据
    let weak_pair = 0.6f64;
    // Product：0.36（证据相互削弱——独立证据合取）
    assert!((ScoreCombiner::Product.conjunct(weak_pair, weak_pair) - 0.36).abs() < 1e-12);
    // Min：0.6（最弱环节——保守保底）
    assert!((ScoreCombiner::Min.conjunct(weak_pair, weak_pair) - 0.6).abs() < 1e-12);
    // Łuka：0.2（严格——快速惩罚）
    assert!((ScoreCombiner::Lukasiewicz.conjunct(weak_pair, weak_pair) - 0.2).abs() < 1e-12);
    // 长链折叠的分化（10 × 0.5）：Product ≈ 0.001 / Min = 0.5 / Łuka = 0
    let chain = vec![0.5f64; 10];
    assert!(
        ScoreCombiner::Product.fold(&chain) < 0.01,
        "Product 长链快速衰减"
    );
    assert!(
        (ScoreCombiner::Min.fold(&chain) - 0.5).abs() < 1e-12,
        "Min 保最弱环节"
    );
    assert_eq!(
        ScoreCombiner::Lukasiewicz.fold(&chain),
        0.0,
        "Łuka 长链归零"
    );
}
