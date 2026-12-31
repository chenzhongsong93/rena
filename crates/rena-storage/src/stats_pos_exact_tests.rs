use super::*;
use crate::cold::writer::write_rcic_from_sorted;
use crate::cold::{
    format::{RcicWriteParams, FLAG_CHECKPOINT_BOUND},
    region::{ColdRegion, ColdSegmentHandle},
    view::ColdSection,
    ColdReadMode, FrozenGraphRun, FrozenTripleRun, COLD_BLOCK_CAP,
};
use crate::dataset::{Dataset, Graph, ResolvedGraphPred, WriteTx};
use crate::index::{recset_insert, Rec24, Rec32};
use crate::stats_builder::{BoundedDistinctU64, RawStatsBuilder};
use crate::{DiskDataset, DiskOptions, Quad};
use rena_rdf::term::{NamedNode, Term};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tempfile::tempdir;

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s.to_string())
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn open_cold_disk(path: &std::path::Path, tenant: u32) -> DiskDataset {
    DiskDataset::open_with_options(
        path,
        tenant,
        DiskOptions {
            enable_ifa: false,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Paged,
            ..DiskOptions::default()
        },
    )
    .unwrap()
}

fn write_test_run_24(dir: &std::path::Path, name: &str, mut pos: Vec<Rec24>) -> FrozenTripleRun {
    pos.sort_unstable();
    let mut spo: Vec<Rec24> = pos.iter().map(|r| Rec24::new(r.c, r.a, r.b)).collect();
    spo.sort_unstable();
    let mut osp: Vec<Rec24> = pos.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    osp.sort_unstable();
    let tmp = dir.join(format!("{name}.tmp"));
    let dst = dir.join(format!("{name}.rci"));
    let params = RcicWriteParams {
        flags: FLAG_CHECKPOINT_BOUND,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 1,
        gspo_pages: 0,
        spo_digest: 1,
        gspo_digest: 0,
    };
    let n = pos.len() as u64;
    let bytes = write_rcic_from_sorted(
        &tmp,
        &dst,
        &params,
        n,
        0,
        &[],
        spo.into_iter().map(Ok),
        pos.into_iter().map(Ok),
        osp.into_iter().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
    )
    .unwrap();
    let region = ColdRegion::open(&dst, ColdReadMode::Paged, 1024 * 1024).unwrap();
    let meta = crate::cold::format::read_and_validate_rcic_meta(&region).unwrap();
    let handle = Arc::new(ColdSegmentHandle::new(
        dst, region, bytes, true, 1, 1, false,
    ));
    let cnt = Arc::new(AtomicU64::new(0));
    FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&cnt)),
        pos: ColdSection::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&cnt)),
        osp: ColdSection::new(Arc::clone(&handle), meta.sections[2], cnt),
        cold_len: n as usize,
    }
}

fn write_test_run_32(dir: &std::path::Path, name: &str, mut gpos: Vec<Rec32>) -> FrozenGraphRun {
    gpos.sort_unstable();
    let mut gspo: Vec<Rec32> = gpos
        .iter()
        .map(|r| Rec32::new(r.g, r.c, r.a, r.b))
        .collect();
    gspo.sort_unstable();
    let mut gosp: Vec<Rec32> = gpos
        .iter()
        .map(|r| Rec32::new(r.g, r.b, r.c, r.a))
        .collect();
    gosp.sort_unstable();
    let tmp = dir.join(format!("{name}.tmp"));
    let dst = dir.join(format!("{name}.rci"));
    let params = RcicWriteParams {
        flags: FLAG_CHECKPOINT_BOUND,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 0,
        gspo_pages: 1,
        spo_digest: 0,
        gspo_digest: 1,
    };
    let mut gcounts: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    for r in &gpos {
        *gcounts.entry(r.g).or_insert(0) += 1;
    }
    let summaries: Vec<(u64, u64)> = gcounts.into_iter().collect();
    let n = gpos.len() as u64;
    let bytes = write_rcic_from_sorted(
        &tmp,
        &dst,
        &params,
        0,
        n,
        &summaries,
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
        gspo.into_iter().map(Ok),
        gosp.into_iter().map(Ok),
        gpos.into_iter().map(Ok),
    )
    .unwrap();
    let region = ColdRegion::open(&dst, ColdReadMode::Paged, 1024 * 1024).unwrap();
    let meta = crate::cold::format::read_and_validate_rcic_meta(&region).unwrap();
    let handle = Arc::new(ColdSegmentHandle::new(
        dst, region, bytes, true, 1, 2, false,
    ));
    let cnt = Arc::new(AtomicU64::new(0));
    FrozenGraphRun {
        handle: Arc::clone(&handle),
        gspo: ColdSection::new(Arc::clone(&handle), meta.sections[3], Arc::clone(&cnt)),
        gosp: ColdSection::new(Arc::clone(&handle), meta.sections[4], Arc::clone(&cnt)),
        gpos: ColdSection::new(Arc::clone(&handle), meta.sections[5], cnt),
        cold_len: n as usize,
    }
}

#[test]
fn valid_block_span_and_gap_advancement_and_u32_max() {
    let dir = tempdir().unwrap();
    let mut pos = Vec::new();
    // 块 0：p=10 填满 128 条；块 1：p=50 填满 128 条；块 2：p=u32::MAX 1 条。
    for i in 0..COLD_BLOCK_CAP as u64 {
        pos.push(Rec24::new(10, i, i + 100));
    }
    for i in 0..COLD_BLOCK_CAP as u64 {
        pos.push(Rec24::new(50, i, i + 500));
    }
    pos.push(Rec24::new(u32::MAX as u64, 1, 2));
    let run = write_test_run_24(dir.path(), "gap24", pos);

    assert_eq!(
        valid_block_span(
            &run.pos,
            Rec24::new(1, 0, 0),
            Rec24::new(5, u64::MAX, u64::MAX)
        )
        .unwrap(),
        None
    );
    assert_eq!(
        valid_block_span(
            &run.pos,
            Rec24::new(10, 0, 0),
            Rec24::new(10, u64::MAX, u64::MAX)
        )
        .unwrap(),
        Some((0, 0))
    );

    let mut core = TieredTripleCore::default();
    core.install_cold_runs(vec![run]);
    assert_eq!(next_default_pred_ge(&core, 0).unwrap(), Some(10));
    assert_eq!(next_default_pred_ge(&core, 11).unwrap(), Some(50));
    assert_eq!(next_default_pred_ge(&core, 51).unwrap(), Some(u32::MAX));
    assert_eq!(
        next_default_pred_ge(&core, u32::MAX).unwrap(),
        Some(u32::MAX)
    );
}

#[test]
fn gpos_range_upper_bound_never_leaks_into_next_graph() {
    let dir = tempdir().unwrap();
    let mut gpos = Vec::new();
    for i in 0..COLD_BLOCK_CAP as u64 {
        gpos.push(Rec32::new(1, 10, i, i + 1));
    }
    // 块 1 首键已进入 g_id = 2
    gpos.push(Rec32::new(2, 5, 0, 0));
    let run = write_test_run_32(dir.path(), "gpos_bound", gpos);
    let mut core = TieredGraphCore::default();
    core.install_cold_runs(
        vec![run],
        [(1, COLD_BLOCK_CAP), (2, 1)].into_iter().collect(),
    );
    // 热树中也在 g_id = 2 放入一条记录
    recset_insert(&mut core.gpos, Rec32::new(2, 20, 0, 0));

    assert_eq!(next_named_pred_ge(&core, 1, 0).unwrap(), Some(10));
    assert_eq!(next_named_pred_ge(&core, 1, 11).unwrap(), None);
    assert_eq!(next_named_pred_ge(&core, 2, 0).unwrap(), Some(5));
    assert_eq!(next_named_pred_ge(&core, 2, 6).unwrap(), Some(20));

    // [M-1] 非 128 对齐跨图共享冷块：g=1(100)、g=2(20, p=5)、g=3(8, p=9) 同在块 0。
    let mut shared = Vec::new();
    for i in 0..100u64 {
        shared.push(Rec32::new(1, 10, i, i + 1));
    }
    for i in 0..20u64 {
        shared.push(Rec32::new(2, 5, i, i + 1));
    }
    for i in 0..8u64 {
        shared.push(Rec32::new(3, 9, i, i + 1));
    }
    let shared_run = write_test_run_32(dir.path(), "gpos_shared_blk", shared);
    let mut sc = TieredGraphCore::default();
    sc.install_cold_runs(
        vec![shared_run],
        [(1, 100), (2, 20), (3, 8)].into_iter().collect(),
    );
    // 无 bs+1：绝不能在 k4[0] == 1 时提前 break 漏掉同块尾部的 g=2 / g=3。
    assert_eq!(next_named_pred_ge(&sc, 1, 0).unwrap(), Some(10));
    assert_eq!(next_named_pred_ge(&sc, 1, 11).unwrap(), None);
    assert_eq!(next_named_pred_ge(&sc, 2, 0).unwrap(), Some(5));
    assert_eq!(next_named_pred_ge(&sc, 2, 6).unwrap(), None);
    assert_eq!(next_named_pred_ge(&sc, 3, 0).unwrap(), Some(9));
    assert_eq!(next_named_pred_ge(&sc, 3, 10).unwrap(), None);

    // 有 bs+1：块 0 末尾为 (g=2, p=5)，块 1 首键为 (g=2, p=50)，必先返回 5 再返回 50。
    let mut shared2 = Vec::new();
    for i in 0..100u64 {
        shared2.push(Rec32::new(1, 10, i, i + 1));
    }
    for i in 0..28u64 {
        shared2.push(Rec32::new(2, 5, i, i + 1));
    }
    shared2.push(Rec32::new(2, 50, 0, 0));
    let shared2_run = write_test_run_32(dir.path(), "gpos_shared_blk2", shared2);
    let mut sc2 = TieredGraphCore::default();
    sc2.install_cold_runs(vec![shared2_run], [(1, 100), (2, 29)].into_iter().collect());
    assert_eq!(next_named_pred_ge(&sc2, 2, 0).unwrap(), Some(5));
    assert_eq!(next_named_pred_ge(&sc2, 2, 6).unwrap(), Some(50));
}

#[test]
fn dual_budget_tombstones_do_not_starve_active_pred() {
    let dir = tempdir().unwrap();
    let mut pos = Vec::new();
    // p=1..=50 全被 hot_del_pos 墓碑删空，p=999 为活跃谓词。
    for p in 1..=50u64 {
        pos.push(Rec24::new(p, 1, 1));
    }
    pos.push(Rec24::new(999, 2, 3));
    let run = write_test_run_24(dir.path(), "tomb", pos);
    let mut core = TieredTripleCore::default();
    core.install_cold_runs(vec![run]);
    for p in 1..=50u64 {
        recset_insert(&mut core.hot_del_pos, Rec24::new(p, 1, 1));
    }

    let mut active_budget = 1usize;
    let mut tomb_budget = 100usize;
    let builder = RawStatsBuilder::new();
    let mut exact = HashMap::new();
    let mut backfilled = HashMap::new();
    collect_default_exact_and_backfill(
        &core,
        &builder,
        &mut exact,
        &mut backfilled,
        &mut active_budget,
        &mut tomb_budget,
    )
    .unwrap();
    assert_eq!(active_budget, 0);
    assert_eq!(tomb_budget, 50);
    assert!(backfilled.contains_key(&999));
    assert_eq!(backfilled[&999].total, 1);

    // 验证 tomb_budget 耗尽时安全停扫。
    let mut active2 = 10usize;
    let mut tomb2 = 5usize;
    let mut backfilled2 = HashMap::new();
    collect_default_exact_and_backfill(
        &core,
        &builder,
        &mut exact,
        &mut backfilled2,
        &mut active2,
        &mut tomb2,
    )
    .unwrap();
    assert_eq!(tomb2, 0);
    assert!(backfilled2.is_empty());
}

#[test]
fn backfill_exact_vs_sampled_vs_tombstone_fallback_and_ds_do_distinct() {
    let dir = tempdir().unwrap();
    let ds = open_cold_disk(dir.path(), 22221);
    let p_rare = nn("https://ex.dev/i222/rare");
    let p_mid = nn("https://ex.dev/i222/mid");
    {
        let mut tx = ds.begin_write().unwrap();
        // p_rare: 10 条，2 个不同 subject，5 个不同 object（证明 ds != do）。
        for i in 0..10u64 {
            tx.insert(&Quad::triple(
                iri(&format!("https://ex.dev/i222/rs/{}", i % 2)),
                p_rare.clone(),
                iri(&format!("https://ex.dev/i222/ro/{}", i % 5)),
            ))
            .unwrap();
        }
        // p_mid: 1,200 条（> RARE_PRED_EXACT_LIMIT 512，走跨冷块 <= 8 块等距采样）。
        for i in 0..1_200u64 {
            tx.insert(&Quad::triple(
                iri(&format!("https://ex.dev/i222/ms/{i:04}")),
                p_mid.clone(),
                iri(&format!("https://ex.dev/i222/mo/{}", i % 30)),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    let snap = ds.debug_snapshot();
    let g = ds.default_graph().unwrap();
    let ResolvedGraphPred::Found(_, p_rare_ord) = g.resolve_graph_pred_ids(None, &p_rare) else {
        panic!("missing p_rare");
    };
    let ResolvedGraphPred::Found(_, p_mid_ord) = g.resolve_graph_pred_ids(None, &p_mid) else {
        panic!("missing p_mid");
    };

    let builder = RawStatsBuilder::new();
    let mut exact = HashMap::new();
    let mut backfilled = HashMap::new();
    let (mut ab, mut tb) = (MAX_POS_EXACT_PREDS, MAX_POS_TOMBSTONE_STEPS);
    collect_default_exact_and_backfill(
        &snap.default_ix.core,
        &builder,
        &mut exact,
        &mut backfilled,
        &mut ab,
        &mut tb,
    )
    .unwrap();
    let rare_b = backfilled.get(&p_rare_ord).unwrap();
    assert_eq!(rare_b.total, 10);
    assert_eq!(rare_b.ds.estimate(), 2);
    assert_eq!(rare_b.dobj.estimate(), 5);

    let mid_b = backfilled.get(&p_mid_ord).unwrap();
    assert_eq!(mid_b.total, 1_200);
    assert!(
        mid_b.sampled > 0 && mid_b.sampled <= (RARE_PRED_SAMPLE_BLOCKS * COLD_BLOCK_CAP) as u64
    );

    // 极端墓碑兜底：将采样块内记录删掉但仍保留 > 512 条有效记录。
    let mut core_fb = snap.default_ix.core.clone();
    let run = core_fb.cold_runs_slice()[0].clone();
    let lo = Rec24::new(p_mid_ord as u64, 0, 0);
    let hi = Rec24::new(p_mid_ord as u64, u64::MAX, u64::MAX);
    let (bs, be) = valid_block_span(&run.pos, lo, hi).unwrap().unwrap();
    let step = (be - bs + 1)
        .div_ceil(RARE_PRED_SAMPLE_BLOCKS as u64)
        .max(1);
    let mut scratch = Vec::new();
    let mut buf = [Rec24::default(); COLD_BLOCK_CAP];
    let mut del_cnt = 0usize;
    let mut blk = bs;
    while blk <= be {
        let cnt = run
            .pos
            .decode_blk_into(blk, &mut scratch, &mut buf)
            .unwrap();
        for rec in &buf[..cnt] {
            if rec.a == p_mid_ord as u64 {
                recset_insert(&mut core_fb.hot_del_pos, *rec);
                del_cnt += 1;
            }
        }
        blk += step;
    }
    let rem = 1_200u64 - del_cnt as u64;
    assert!(
        rem > RARE_PRED_EXACT_LIMIT as u64,
        "fallback test must stay above RARE_PRED_EXACT_LIMIT, got rem={rem}"
    );
    let fb = backfill_default_pred(&core_fb, p_mid_ord, rem).unwrap();
    assert_eq!(fb.total, rem);
    assert!(fb.sampled > 0);
}

#[test]
fn pair_count_is_clamped_and_named_empty_graph_skipped() {
    let mut b = RawStatsBuilder::new();
    for s in 0..20u64 {
        b.ingest(s, 1, 100 + s);
        b.ingest(s, 2, 200 + s);
    }
    // 真实 exact_total 把 p=1 压到 5，scale=10 时 raw pair_count=20*10=200 必须被钳位到 5。
    let mut exact = HashMap::new();
    exact.insert(1, 5);
    let n1 = nn("https://ex.dev/i222/p1");
    let n2 = nn("https://ex.dev/i222/p2");
    let st = b
        .finalize_scaled_with_exact(
            10.0,
            &exact,
            &|p| Ok(Some(if p == 1 { n1.clone() } else { n2.clone() })),
            &|oid| Ok(iri(&format!("https://ex.dev/i222/o/{oid}"))),
        )
        .unwrap();
    assert_eq!(st.per_predicate[&n1].total, 5);
    assert_eq!(st.per_predicate[&n2].total, 200);
    // pair_count 累加 S+O 两侧共现，上界为 2 * min(5, 200) = 10（从 200 精确钳位）。
    assert_eq!(st.pair_count[&(n1.clone(), n2.clone())], 10);

    // 验证空命名图（exact_g == 0）直接跳过而不解码图名。
    let dir = tempdir().unwrap();
    let ds = open_cold_disk(dir.path(), 22222);
    let mut core = TieredGraphCore::default();
    core.graph_counts.insert(0xDEAD_BEEF, 0);
    let builders = HashMap::new();
    let mut exact_named = HashMap::new();
    let mut backfilled_named = HashMap::new();
    let (mut ab, mut tb) = (MAX_POS_EXACT_PREDS, MAX_POS_TOMBSTONE_STEPS);
    collect_named_exact_and_backfill(
        &core,
        &builders,
        &mut exact_named,
        &mut backfilled_named,
        &mut ab,
        &mut tb,
    )
    .unwrap();
    assert!(exact_named.is_empty());
    assert!(backfilled_named.is_empty());
    let _ = (BoundedDistinctU64::new(), ds);
}
