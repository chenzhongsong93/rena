//! WP-P1-2（GitCode Issue #114 · DEC-010 / RENA-SPQ-NEW-01）：Mask-First PPR
//! 核心测试套件。
//!
//! 覆盖：
//! 1. 掩码节点得分精确 0.0 且可见节点分数与物理移除敏感节点后的图误差 < 1e-12（零 dangling/n 污染）
//! 2. `skip_literals = true` 阻断通过共有 Literal 节点的跨角色短路
//! 3. `cancel = AtomicBool(true)` 与非法 damping fail-closed 返回空
//! 4. 乱序输入 Quad 与多种子输入序确定性完全一致
//! 5. 无掩码模式下与 `ppr_over_graph_content` 数值对齐

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::GraphName;
use rena_sparql::exec::ppr::{
    ppr_core_masked, ppr_over_graph_content, ppr_over_graph_content_masked,
};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

const EX: &str = "https://ex.dev/ppr#";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn iri(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn lit(lexical: &str) -> Term {
    Term::Literal(Literal {
        lexical: lexical.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn edge(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(iri(s), nn(p), iri(o))
}

fn score_map(rows: &[(Term, f64)]) -> BTreeMap<Term, f64> {
    rows.iter().map(|(t, s)| (t.clone(), *s)).collect()
}

fn dataset_from(quads: &[Quad]) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("begin_write");
    for q in quads {
        tx.insert(q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

// 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（DEC-010 前置掩码防 dangling/n 污染）
#[test]
fn spq_new01_mask_excludes_secret_nodes_without_dangling_pollution() {
    let visible_quads = vec![
        edge("alice", "knows", "bob"),
        edge("bob", "knows", "carol"),
        edge("carol", "knows", "dave"),
    ];
    let full_quads = vec![
        edge("alice", "knows", "bob"),
        edge("bob", "knows", "carol"),
        edge("carol", "knows", "dave"),
        // 秘密悬空叶子节点 + 秘密中继桥 + 秘密孤立自环 + 受限谓词边
        edge("alice", "knows", "secret_leaf"),
        edge("bob", "knows", "secret_hub"),
        edge("secret_hub", "knows", "eve_hidden"),
        edge("secret_self", "knows", "secret_self"),
        edge("alice", "covert_link", "dave"),
    ];

    let blocked_nodes: BTreeSet<Term> = [
        iri("secret_leaf"),
        iri("secret_hub"),
        iri("eve_hidden"),
        iri("secret_self"),
    ]
    .into_iter()
    .collect();
    let allow_node = |t: &Term| !blocked_nodes.contains(t);
    let covert_pred = nn("covert_link");
    let allow_quad = |q: &Quad| q.p != covert_pred;

    let masked = ppr_core_masked(
        full_quads.clone(),
        &[iri("alice")],
        0.5,
        None,
        Some(&allow_quad),
        Some(&allow_node),
        false,
        None,
    );
    let physical = ppr_core_masked(
        visible_quads.clone(),
        &[iri("alice")],
        0.5,
        None,
        None,
        None,
        false,
        None,
    );

    let masked_scores = score_map(&masked);
    let physical_scores = score_map(&physical);

    // 被掩码节点绝不进入返回结果，得分精确为 0.0
    for hidden in ["secret_leaf", "secret_hub", "eve_hidden", "secret_self"] {
        assert_eq!(
            masked_scores.get(&iri(hidden)).copied().unwrap_or(0.0),
            0.0,
            "掩码节点 {hidden} 分数必须精确为 0.0"
        );
        assert!(
            !masked.iter().any(|(t, _)| t == &iri(hidden)),
            "掩码节点 {hidden} 不得出现在返回列表"
        );
    }

    // 与物理移除敏感节点/边后的图对齐，误差 < 1e-12（零 dangling/n 污染）
    assert_eq!(masked.len(), physical.len(), "可见节点数必须一致");
    for (term, p_score) in &physical_scores {
        let m_score = masked_scores.get(term).copied().unwrap_or(0.0);
        assert!(
            (m_score - p_score).abs() < 1e-12,
            "可见节点 {term:?} 分数漂移过大: masked={m_score}, physical={p_score}"
        );
    }

    // 灵敏度对照：若不掩码全图运行，dangling/度数变化会明显偏离 physical（> 1e-3）
    let unmasked_full = ppr_core_masked(
        full_quads,
        &[iri("alice")],
        0.5,
        None,
        None,
        None,
        false,
        None,
    );
    let unmasked_alice = score_map(&unmasked_full)[&iri("alice")];
    assert!(
        (unmasked_alice - physical_scores[&iri("alice")]).abs() > 1e-3,
        "对照基线必须产生可观测偏移以证明无污染检查有效"
    );
}

// 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（DEC-010 种子前置校验）
#[test]
fn spq_new01_mask_filters_disallowed_seeds_before_scoring() {
    let quads = vec![
        edge("alice", "knows", "bob"),
        edge("secret_actor", "knows", "bob"),
        Quad::triple(iri("alice"), nn("alias"), lit("A-01")),
    ];
    let allow_node = |t: &Term| match t {
        Term::NamedNode(n) => !n.0.contains("secret"),
        _ => true,
    };

    // 混合合法与被掩码种子时，只用合法种子（reset 不被被掩码种子稀释）
    let mixed = ppr_core_masked(
        quads.clone(),
        &[iri("alice"), iri("secret_actor")],
        0.5,
        None,
        None,
        Some(&allow_node),
        false,
        None,
    );
    let single = ppr_core_masked(
        vec![
            edge("alice", "knows", "bob"),
            Quad::triple(iri("alice"), nn("alias"), lit("A-01")),
        ],
        &[iri("alice")],
        0.5,
        None,
        None,
        None,
        false,
        None,
    );
    assert_eq!(mixed, single, "被掩码种子不得参与 reset 权重分配");

    // 全部种子被 allow_node 拒绝 → fail-closed 空解
    let only_secret = ppr_core_masked(
        quads.clone(),
        &[iri("secret_actor")],
        0.5,
        None,
        None,
        Some(&allow_node),
        false,
        None,
    );
    assert!(only_secret.is_empty(), "全部种子被掩码应返回空");

    // skip_literals = true 时字面量种子同样被拦截
    let lit_seed = ppr_core_masked(quads, &[lit("A-01")], 0.5, None, None, None, true, None);
    assert!(lit_seed.is_empty(), "skip_literals=true 应拒绝字面量种子");
}

// 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（skip_literals 阻断共有字面量跨角色短路）
#[test]
fn spq_new01_skip_literals_blocks_cross_actor_literal_shortcut() {
    let quads = vec![
        edge("alice", "knows", "clue_a"),
        Quad::triple(iri("alice"), nn("code"), lit("SHARED-CIPHER-42")),
        Quad::triple(iri("spy"), nn("code"), lit("SHARED-CIPHER-42")),
        edge("spy", "knows", "clue_spy"),
    ];

    // 对照：skip_literals = false 时，共有字面量形成 2 跳短路把质量传播给 spy
    let with_literals = ppr_core_masked(
        quads.clone(),
        &[iri("alice")],
        0.5,
        None,
        None,
        None,
        false,
        None,
    );
    let with_lit_scores = score_map(&with_literals);
    assert!(
        with_lit_scores.get(&iri("spy")).copied().unwrap_or(0.0) > 0.0,
        "未跳过字面量时应发生跨角色传播"
    );

    // 启用 skip_literals = true：彻底阻断通过共有 Literal 节点的跨角色短路
    let blocked = ppr_core_masked(quads, &[iri("alice")], 0.5, None, None, None, true, None);
    let blocked_scores = score_map(&blocked);
    assert_eq!(
        blocked_scores
            .get(&lit("SHARED-CIPHER-42"))
            .copied()
            .unwrap_or(0.0),
        0.0,
        "字面量节点本身不得入集"
    );
    assert_eq!(
        blocked_scores.get(&iri("spy")).copied().unwrap_or(0.0),
        0.0,
        "spy 不得通过共有字面量被泄露"
    );
    assert_eq!(
        blocked_scores.get(&iri("clue_spy")).copied().unwrap_or(0.0),
        0.0,
        "clue_spy 不得通过共有字面量被泄露"
    );

    let isolated_alice = ppr_core_masked(
        vec![edge("alice", "knows", "clue_a")],
        &[iri("alice")],
        0.5,
        None,
        None,
        None,
        true,
        None,
    );
    assert_eq!(
        blocked, isolated_alice,
        "跳过字面量后应与仅含可见关系边图完全等价"
    );
}

// 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（cancel 协作取消与非法参数 fail-closed）
#[test]
fn spq_new01_cancel_returns_empty_fail_closed() {
    let quads = vec![edge("a", "knows", "b"), edge("b", "knows", "c")];
    let ds = dataset_from(&quads);
    let g = ds.default_graph().expect("default_graph");

    // 预置 cancel = true：直接返回空
    let cancelled = AtomicBool::new(true);
    assert!(ppr_core_masked(
        quads.clone(),
        &[iri("a")],
        0.5,
        None,
        None,
        None,
        false,
        Some(&cancelled),
    )
    .is_empty());
    assert!(ppr_over_graph_content_masked(
        &g,
        &GraphName::Default,
        &[iri("a")],
        0.5,
        None,
        None,
        None,
        false,
        Some(&cancelled),
    )
    .is_empty());

    // 流式扫描途中触发 cancel = true：立即 fail-closed 返回空
    let mid_cancel = AtomicBool::new(false);
    let seen = Cell::new(0usize);
    let cancel_on_second = |_q: &Quad| {
        let next = seen.get() + 1;
        seen.set(next);
        if next >= 2 {
            mid_cancel.store(true, Ordering::SeqCst);
        }
        true
    };
    let mid_res = ppr_core_masked(
        quads.clone(),
        &[iri("a")],
        0.5,
        None,
        Some(&cancel_on_second),
        None,
        false,
        Some(&mid_cancel),
    );
    assert!(mid_res.is_empty(), "扫描期间取消必须 fail-closed 返回空");

    // 非法 damping ∉ (0, 1) fail-closed
    for bad in [0.0, 1.0, -0.2, 1.5, f64::NAN, f64::INFINITY] {
        assert!(
            ppr_core_masked(
                quads.clone(),
                &[iri("a")],
                bad,
                None,
                None,
                None,
                false,
                None
            )
            .is_empty(),
            "非法 damping={bad} 必须返回空"
        );
    }

    // cancel = false 正常产出结果
    let active = AtomicBool::new(false);
    let ok = ppr_core_masked(
        quads,
        &[iri("a")],
        0.5,
        None,
        None,
        None,
        false,
        Some(&active),
    );
    assert_eq!(ok.len(), 3);
}

// 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（乱序输入 Quad 确定性一致）
#[test]
fn spq_new01_permuted_quads_and_seeds_are_deterministic() {
    // 含对称同分节点（b1/b2）、重边、自环与字面量，验证全排列输出逐字节一致
    let base = vec![
        edge("hub", "knows", "b1"),
        edge("hub", "knows", "b2"),
        edge("hub", "trusts", "b1"),
        edge("b1", "knows", "tail1"),
        edge("b2", "knows", "tail2"),
        edge("hub", "knows", "hub"),
        edge("b2", "knows", "leaf"),
        Quad::triple(iri("leaf"), nn("tag"), lit("L1")),
    ];
    let mut rev = base.clone();
    rev.reverse();
    let interleaved = vec![
        base[5].clone(),
        base[2].clone(),
        base[7].clone(),
        base[0].clone(),
        base[4].clone(),
        base[1].clone(),
        base[6].clone(),
        base[3].clone(),
    ];
    let rotated = vec![
        base[3].clone(),
        base[4].clone(),
        base[5].clone(),
        base[6].clone(),
        base[7].clone(),
        base[0].clone(),
        base[1].clone(),
        base[2].clone(),
    ];

    let preds: HashSet<NamedNode> = [nn("knows"), nn("trusts")].into_iter().collect();
    let expected = ppr_core_masked(
        base,
        &[iri("hub"), iri("leaf")],
        0.5,
        Some(&preds),
        None,
        None,
        true,
        None,
    );
    assert!(!expected.is_empty());

    for (idx, perm) in [rev, interleaved, rotated].into_iter().enumerate() {
        let got = ppr_core_masked(
            perm,
            &[iri("leaf"), iri("hub")],
            0.5,
            Some(&preds),
            None,
            None,
            true,
            None,
        );
        assert_eq!(got, expected, "第 {idx} 组乱序输入结果必须完全一致");
    }
}

// 覆盖:specs/sparql-query/spec.md RENA-SPQ-NEW-01（无掩码模式与 ppr_over_graph_content 数值对齐）
#[test]
fn spq_new01_unmasked_matches_ppr_over_graph_content() {
    let g_name = nn("graph_alpha");
    let default_quads = vec![
        edge("a", "knows", "b"),
        edge("b", "knows", "c"),
        edge("a", "trusts", "b"),
        edge("c", "knows", "c"),
        edge("a", "dangling_ref", "d"),
        Quad::triple(iri("b"), nn("label"), lit("Beta")),
    ];
    let mut all_quads = default_quads.clone();
    for q in &default_quads {
        all_quads.push(Quad {
            g: Some(g_name.clone()),
            ..q.clone()
        });
    }
    let ds = dataset_from(&all_quads);
    let g = ds.default_graph().expect("default_graph");

    let seed_strs = vec![format!("{EX}a")];
    let seed_terms = vec![iri("a")];
    let pred_strs = vec![format!("{EX}knows"), format!("{EX}trusts")];
    let pred_set: HashSet<NamedNode> = [nn("knows"), nn("trusts")].into_iter().collect();

    for (target, preds_s, preds_nn) in [
        (&GraphName::Default, None, None),
        (
            &GraphName::Default,
            Some(pred_strs.as_slice()),
            Some(&pred_set),
        ),
        (&GraphName::Named(g_name.clone()), None, None),
        (
            &GraphName::Named(g_name),
            Some(pred_strs.as_slice()),
            Some(&pred_set),
        ),
    ] {
        let orig = ppr_over_graph_content(&g, target, &seed_strs, 0.5, preds_s);
        let masked = ppr_over_graph_content_masked(
            &g,
            target,
            &seed_terms,
            0.5,
            preds_nn,
            None,
            None,
            false,
            None,
        );
        assert_eq!(orig.len(), masked.len(), "目标 {target:?} 节点数必须一致");
        let orig_map = score_map(&orig);
        let masked_map = score_map(&masked);
        for (term, orig_score) in orig_map {
            let masked_score = masked_map.get(&term).copied().unwrap_or(0.0);
            assert!(
                (orig_score - masked_score).abs() < 1e-12,
                "目标 {target:?} 节点 {term:?} 数值偏差过大: orig={orig_score}, masked={masked_score}"
            );
        }
    }

    // GraphName::Variable / Enumerate fail-closed 一致
    let var_target = GraphName::Variable(rena_sparql::algebra::Variable("g".to_string()));
    assert!(ppr_over_graph_content_masked(
        &g,
        &var_target,
        &seed_terms,
        0.5,
        None,
        None,
        None,
        false,
        None,
    )
    .is_empty());
    let enum_target = GraphName::Enumerate { backfill: None };
    assert!(ppr_over_graph_content_masked(
        &g,
        &enum_target,
        &seed_terms,
        0.5,
        None,
        None,
        None,
        false,
        None,
    )
    .is_empty());
}
