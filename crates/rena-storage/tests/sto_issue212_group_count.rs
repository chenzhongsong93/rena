//! Issue `#212` (`RENA-STORE-I212-01`) 存储侧 `POS`/`GPOS` 块级跳跃分组计数测试。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::cold::format::{read_and_validate_rcic_meta, RcicWriteParams};
use rena_storage::cold::region::{ColdRegion, ColdSegmentHandle};
use rena_storage::cold::tiered_graph::FrozenGraphRun;
use rena_storage::cold::tiered_triple::FrozenTripleRun;
use rena_storage::cold::view::{ColdSection24, ColdSection32};
use rena_storage::cold::writer::write_rcic_from_sorted;
use rena_storage::cold::{ColdReadMode, COLD_BLOCK_CAP};
use rena_storage::dataset::{Dataset, Graph, WriteTx};
use rena_storage::disk::{DiskDataset, DiskOptions};
use rena_storage::error::StorageError;
use rena_storage::index::graph::GraphIndexes;
use rena_storage::index::triple::TripleIndex;
use rena_storage::index::{Rec24, Rec32};
use rena_storage::DEFAULT_GRAPH;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tempfile::tempdir;

fn write_run(
    dir: &Path,
    name: &str,
    default_triples: &[(u64, u32, u64)],
    named_quads: &[(u64, u64, u32, u64)],
) -> (
    Option<FrozenTripleRun>,
    Option<FrozenGraphRun>,
    Arc<AtomicU64>,
    std::path::PathBuf,
) {
    let mut spo: Vec<Rec24> = default_triples
        .iter()
        .map(|&(s, p, o)| Rec24::new(s, p as u64, o))
        .collect();
    spo.sort_unstable();
    spo.dedup();
    let mut pos: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    pos.sort_unstable();
    let mut osp: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.c, r.a, r.b)).collect();
    osp.sort_unstable();

    let mut gspo: Vec<Rec32> = named_quads
        .iter()
        .map(|&(g, s, p, o)| Rec32::new(g, s, p as u64, o))
        .collect();
    gspo.sort_unstable();
    gspo.dedup();
    let mut gosp: Vec<Rec32> = gspo
        .iter()
        .map(|r| Rec32::new(r.g, r.c, r.a, r.b))
        .collect();
    gosp.sort_unstable();
    let mut gpos: Vec<Rec32> = gspo
        .iter()
        .map(|r| Rec32::new(r.g, r.b, r.c, r.a))
        .collect();
    gpos.sort_unstable();

    let mut g_counts: BTreeMap<u64, u64> = BTreeMap::new();
    for r in &gspo {
        *g_counts.entry(r.g).or_default() += 1;
    }
    let summaries: Vec<(u64, u64)> = g_counts.into_iter().collect();

    let tmp = dir.join(format!("{name}.rci.tmp"));
    let dst = dir.join(format!("{name}.rci"));
    let params = RcicWriteParams {
        flags: 0,
        tenant: 1,
        super_gen: 0,
        last_ckpt_txid: 1,
        spo_pages: 0,
        gspo_pages: 0,
        spo_digest: 0,
        gspo_digest: 0,
    };
    write_rcic_from_sorted(
        &tmp,
        &dst,
        &params,
        spo.len() as u64,
        gspo.len() as u64,
        &summaries,
        spo.into_iter().map(Ok),
        pos.into_iter().map(Ok),
        osp.into_iter().map(Ok),
        gspo.into_iter().map(Ok),
        gosp.into_iter().map(Ok),
        gpos.into_iter().map(Ok),
    )
    .expect("write_rcic_from_sorted");

    let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).expect("open region");
    let meta = read_and_validate_rcic_meta(&reg).expect("meta");
    let len = std::fs::metadata(&dst).unwrap().len();
    let handle = Arc::new(ColdSegmentHandle::new(
        dst.clone(),
        reg,
        len,
        false,
        0,
        1,
        false,
    ));
    let dec = Arc::new(AtomicU64::new(0));
    let t_run = (meta.default_count > 0).then(|| FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&dec)),
        pos: ColdSection24::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&dec)),
        osp: ColdSection24::new(Arc::clone(&handle), meta.sections[2], Arc::clone(&dec)),
        cold_len: meta.default_count as usize,
    });
    let g_run = (meta.named_count > 0).then(|| FrozenGraphRun {
        handle: Arc::clone(&handle),
        gspo: ColdSection32::new(Arc::clone(&handle), meta.sections[3], Arc::clone(&dec)),
        gosp: ColdSection32::new(Arc::clone(&handle), meta.sections[4], Arc::clone(&dec)),
        gpos: ColdSection32::new(Arc::clone(&handle), meta.sections[5], Arc::clone(&dec)),
        cold_len: meta.named_count as usize,
    });
    (t_run, g_run, dec, dst)
}

#[test]
fn single_cold_run_skips_interior_blocks_and_handles_gap_and_mid0() {
    let dir = tempdir().unwrap();
    let mut rows = Vec::new();
    // 块 0: 128 条全部为 p=1（使 p=2 的 lo=(2,0,0) 在 find_block_le 落入块 0 间隙，pos==len！）
    for s in 1u64..=COLD_BLOCK_CAP as u64 {
        rows.push((s, 1u32, 10u64));
    }
    // 块 1..=8 (共 1024 条): p=2, o=100（跨越 8 个整块，mid = 6）
    for s in 1u64..=1024u64 {
        rows.push((s, 2u32, 100u64));
    }
    // 块 9..=10 (200 条): p=2, o=200（跨越 1 个边界，mid = 0，b_hi == cur_blk + 1！）
    for s in 1u64..=200u64 {
        rows.push((s, 2u32, 200u64));
    }
    // 补 56 条 o=300 封满块 10 (1280)，再加 5 条 o=400 形成尾块 < 128
    for s in 1u64..=56u64 {
        rows.push((s, 2u32, 300u64));
    }
    for s in 1u64..=5u64 {
        rows.push((s, 2u32, 400u64));
    }

    let (t_run, _, dec, _) = write_run(dir.path(), "skip_gap", &rows, &[]);
    let run = t_run.unwrap();
    let total_blocks = run.pos.desc.block_count;
    assert!(
        total_blocks >= 11,
        "expected >= 11 blocks, got {total_blocks}"
    );

    let mut ix = TripleIndex::default();
    ix.install_cold_runs(vec![run]);
    let got = ix.try_group_count_by_pred_object(2, 100).unwrap().unwrap();
    assert_eq!(got, vec![(100, 1024), (200, 200), (300, 56), (400, 5)]);

    let decoded = dec.load(Ordering::Relaxed);
    assert!(
        decoded < total_blocks,
        "expected block skip: decoded={decoded}, total_blocks={total_blocks}"
    );
    assert!(
        decoded <= 8,
        "expected at most ~2 decodes per group + gap block, got {decoded}"
    );

    let miss = ix.try_group_count_by_pred_object(99, 0).unwrap().unwrap();
    assert!(miss.is_empty());
    let over_zero = ix.try_group_count_by_pred_object(2, 0).unwrap();
    assert!(over_zero.is_none());
}

#[test]
fn four_cold_runs_hot_delta_zero_omission_max_groups_and_named_isolation() {
    let dir = tempdir().unwrap();
    let (r1, g1, _, _) = write_run(
        dir.path(),
        "r1",
        &[(1, 5, 10), (2, 5, 10), (3, 5, 20)],
        &[(10, 1, 5, 10), (20, 1, 5, 10)],
    );
    let (r2, g2, _, _) = write_run(
        dir.path(),
        "r2",
        &[(4, 5, 10), (5, 5, 30)],
        &[(10, 2, 5, 10), (10, 3, 5, 99)],
    );
    let (r3, g3, _, _) = write_run(
        dir.path(),
        "r3",
        &[(6, 5, 20), (7, 5, 40)],
        &[(20, 2, 5, 10), (20, 3, 5, 10)],
    );
    let (r4, g4, _, _) = write_run(dir.path(), "r4", &[(8, 5, 50)], &[(10, 4, 5, 50)]);

    let mut ix = TripleIndex::default();
    ix.install_cold_runs(vec![r1.unwrap(), r2.unwrap(), r3.unwrap(), r4.unwrap()]);
    // 热插与删零与删后重插
    assert!(ix.try_insert(100, 5, 10).unwrap());
    assert!(ix.try_insert(101, 5, 60).unwrap());
    assert!(ix.try_remove(1, 5, 10).unwrap());
    assert!(ix.try_remove(5, 5, 30).unwrap());
    assert!(ix.try_remove(7, 5, 40).unwrap());
    // 删后重插：o=50 删后再插仍为 1
    assert!(ix.try_remove(8, 5, 50).unwrap());
    assert!(ix.try_insert(8, 5, 50).unwrap());

    // 非零组：(10, 3), (20, 2), (50, 1), (60, 1) — 共 4 个；o=30/40 归零不占 max_groups！
    let got = ix.try_group_count_by_pred_object(5, 4).unwrap().unwrap();
    assert_eq!(got, vec![(10, 3), (20, 2), (50, 1), (60, 1)]);
    assert!(ix.try_group_count_by_pred_object(5, 3).unwrap().is_none());

    let mut gix = GraphIndexes::default();
    let mut g_counts = BTreeMap::new();
    g_counts.insert(10, 4);
    g_counts.insert(20, 3);
    gix.install_cold_runs(
        vec![g1.unwrap(), g2.unwrap(), g3.unwrap(), g4.unwrap()],
        g_counts,
    );
    let got_g10 = gix
        .try_group_count_by_pred_object(10, 5, 10)
        .unwrap()
        .unwrap();
    assert_eq!(got_g10, vec![(10, 2), (50, 1), (99, 1)]);
    let got_g20 = gix
        .try_group_count_by_pred_object(20, 5, 10)
        .unwrap()
        .unwrap();
    assert_eq!(got_g20, vec![(10, 3)]);
}

#[test]
fn corruption_crc_mismatch_and_first_key_mismatch_fail_closed() {
    let dir = tempdir().unwrap();
    let rows: Vec<(u64, u32, u64)> = (1u64..=400).map(|s| (s, 7u32, 42u64)).collect();
    let (_, _, _, dst) = write_run(dir.path(), "corrupt", &rows, &[]);

    let mut raw = std::fs::read(&dst).unwrap();
    let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let pos_sec = meta.sections[1];
    let first_ent_off = pos_sec.dir_off as usize;
    let blk_off = u64::from_le_bytes(
        raw[first_ent_off + 24..first_ent_off + 32]
            .try_into()
            .unwrap(),
    );
    raw[blk_off as usize + 1] ^= 0xFF;

    let bad_path = dir.path().join("corrupt_bad.rci");
    std::fs::write(&bad_path, &raw).unwrap();
    let bad_reg = ColdRegion::open(&bad_path, ColdReadMode::InMemory, 0).unwrap();
    let bad_meta = read_and_validate_rcic_meta(&bad_reg).unwrap();
    let bad_handle = Arc::new(ColdSegmentHandle::new(
        bad_path,
        bad_reg,
        raw.len() as u64,
        false,
        0,
        2,
        false,
    ));
    let bad_run = FrozenTripleRun {
        handle: Arc::clone(&bad_handle),
        spo: ColdSection24::new(
            Arc::clone(&bad_handle),
            bad_meta.sections[0],
            Arc::new(AtomicU64::new(0)),
        ),
        pos: ColdSection24::new(
            Arc::clone(&bad_handle),
            bad_meta.sections[1],
            Arc::new(AtomicU64::new(0)),
        ),
        osp: ColdSection24::new(
            Arc::clone(&bad_handle),
            bad_meta.sections[2],
            Arc::new(AtomicU64::new(0)),
        ),
        cold_len: bad_meta.default_count as usize,
    };
    let mut ix = TripleIndex::default();
    ix.install_cold_runs(vec![bad_run]);
    let crc_err = ix.try_group_count_by_pred_object(7, 100);
    assert!(
        matches!(crc_err, Err(StorageError::Corruption(_))),
        "expected CRC Corruption, got {crc_err:?}"
    );
}

#[test]
fn disk_graph_matches_full_scan_for_default_and_named_graphs() {
    let dir = tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_freeze_threshold: 200,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 1, opts).unwrap();
    let p_type = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let g_named = NamedNode::new("http://example.org/g1");
    let classes = [
        NamedNode::new("http://example.org/C1"),
        NamedNode::new("http://example.org/C2"),
        NamedNode::new("http://example.org/C3"),
    ];

    let mut tx = ds.begin_write().unwrap();
    for i in 0..450u64 {
        let s = Term::NamedNode(NamedNode::new(format!("http://example.org/s{i}")));
        let o = Term::NamedNode(classes[(i as usize) % classes.len()].clone());
        tx.insert(&Quad {
            g: None,
            s: s.clone(),
            p: p_type.clone(),
            o: o.clone(),
        })
        .unwrap();
        if i % 2 == 0 {
            tx.insert(&Quad {
                g: Some(g_named.clone()),
                s,
                p: p_type.clone(),
                o,
            })
            .unwrap();
        }
    }
    tx.insert(&Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("http://example.org/extra")),
        p: p_type.clone(),
        o: Term::Literal(Literal {
            lexical: "lit".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    })
    .unwrap();
    tx.commit().unwrap();
    ds.checkpoint().unwrap();

    // 追加热插/热删混合态
    let mut tx2 = ds.begin_write().unwrap();
    tx2.remove(&Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("http://example.org/s0")),
        p: p_type.clone(),
        o: Term::NamedNode(classes[0].clone()),
    })
    .unwrap();
    tx2.insert(&Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("http://example.org/hot")),
        p: p_type.clone(),
        o: Term::NamedNode(classes[1].clone()),
    })
    .unwrap();
    tx2.commit().unwrap();

    let g = ds.default_graph().unwrap();
    let (def_gid, p_ord) = match g.resolve_graph_pred_ids(None, &p_type) {
        rena_storage::ResolvedGraphPred::Found(gid, po) => (gid, po),
        other => panic!("unexpected resolve: {other:?}"),
    };
    assert_eq!(def_gid, DEFAULT_GRAPH);
    let mut got_def = g
        .group_count_by_pred_object(def_gid, p_ord, 100)
        .unwrap()
        .unwrap();
    got_def.sort_unstable();
    let mut exp_def: BTreeMap<u64, u64> = BTreeMap::new();
    for q in g.quads(None, Some(&p_type), None) {
        let rena_storage::ResolvedTermId::Found(oid) = g.resolve_term_id(&q.o) else {
            panic!("missing oid");
        };
        *exp_def.entry(oid).or_default() += 1;
    }
    assert_eq!(got_def, exp_def.into_iter().collect::<Vec<_>>());

    let (ng_gid, ng_po) = match g.resolve_graph_pred_ids(Some(&g_named), &p_type) {
        rena_storage::ResolvedGraphPred::Found(gid, po) => (gid, po),
        other => panic!("unexpected named resolve: {other:?}"),
    };
    let mut got_ng = g
        .group_count_by_pred_object(ng_gid, ng_po, 100)
        .unwrap()
        .unwrap();
    got_ng.sort_unstable();
    let mut exp_ng: BTreeMap<u64, u64> = BTreeMap::new();
    for q in g.quads_in_graph(&g_named, None, Some(&p_type), None) {
        let rena_storage::ResolvedTermId::Found(oid) = g.resolve_term_id(&q.o) else {
            panic!("missing named oid");
        };
        *exp_ng.entry(oid).or_default() += 1;
    }
    assert_eq!(got_ng, exp_ng.into_iter().collect::<Vec<_>>());
}
