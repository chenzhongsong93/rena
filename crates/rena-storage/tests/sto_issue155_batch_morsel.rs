//! Issue `#155` Phase 1 TDD 测试：存储层 `NativeReadHandle`、`split_id_scan_morsels`、
//! `ColdProbeCache`、`probe_{spo,ops}_batch`、`contains_batch` 与 Fail-Closed / 快照退休边界。

use rena_rdf::dict::make_term_id;
use rena_rdf::inline_term::encode_inline_i64;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::cold::batch_probe::{probe_spo_section_with_cache, ColdProbeCache24};
use rena_storage::cold::format::{
    read_and_validate_rcic_meta, RcicWriteParams, SectionKind, RCIC_DIR24_SIZE,
};
use rena_storage::cold::morsel_split::{
    make_overflow_test_cursor, open_graph_morsel_cursor_for_test,
    open_triple_morsel_cursor_for_test, split_graph_morsels_for_test, split_tiered_range_for_test,
};
use rena_storage::cold::region::{ColdRegion, ColdSegmentHandle};
use rena_storage::cold::tiered_graph::TieredGraphCore;
use rena_storage::cold::tiered_triple::TieredTripleCore;
use rena_storage::cold::view::{ColdSection24, ColdSection32};
use rena_storage::cold::writer::write_rcic_from_sorted;
use rena_storage::cold::{ColdReadMode, FrozenGraphRun, FrozenTripleRun};
use rena_storage::index::{Rec24, Rec32};
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, IdScanMorsel, MemoryDataset, MorselCursor,
    StorageError, WriteTx, DEFAULT_GRAPH, MORSEL_BATCH_CAP,
};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tempfile::tempdir;

fn tid(ord: u32) -> u64 {
    make_term_id(0, 0, ord)
}

fn pred_nn(name: &str) -> NamedNode {
    NamedNode::new(format!("urn:p:{name}"))
}

fn iri_term(iri: &str) -> Term {
    Term::NamedNode(NamedNode::new(iri))
}

fn drain_morsels(
    open_cur: impl Fn(&IdScanMorsel) -> Box<dyn MorselCursor>,
    morsels: &[IdScanMorsel],
) -> BTreeSet<(u64, u32, u64)> {
    let mut got = BTreeSet::new();
    for m in morsels {
        let mut cur = open_cur(m);
        let mut buf = [(0u64, 0u32, 0u64); MORSEL_BATCH_CAP];
        loop {
            let n = cur.fill_batch(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            for &row in &buf[..n] {
                assert!(got.insert(row), "morsel 间出现重复三元组");
            }
        }
    }
    got
}

fn int_term(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn build_cold_runs(
    dir: &Path,
    name: &str,
    default_triples: &[(u64, u32, u64)],
    named_quads: &[(u64, u64, u32, u64)],
) -> (std::path::PathBuf, FrozenTripleRun, FrozenGraphRun) {
    let tmp = dir.join(format!("{name}.tmp"));
    let dst = dir.join(format!("{name}.rci"));
    let sort24 = |f: fn(&(u64, u32, u64)) -> Rec24| {
        let mut v: Vec<_> = default_triples.iter().map(f).collect();
        v.sort_unstable();
        v
    };
    let (spo, pos, osp) = (
        sort24(|&(s, p, o)| Rec24::new(s, p as u64, o)),
        sort24(|&(s, p, o)| Rec24::new(p as u64, o, s)),
        sort24(|&(s, p, o)| Rec24::new(o, s, p as u64)),
    );
    let sort32 = |f: fn(&(u64, u64, u32, u64)) -> Rec32| {
        let mut v: Vec<_> = named_quads.iter().map(f).collect();
        v.sort_unstable();
        v
    };
    let (gspo, gosp, gpos) = (
        sort32(|&(g, s, p, o)| Rec32::new(g, s, p as u64, o)),
        sort32(|&(g, s, p, o)| Rec32::new(g, o, s, p as u64)),
        sort32(|&(g, s, p, o)| Rec32::new(g, p as u64, o, s)),
    );

    let mut g_counts: HashMap<u64, u64> = HashMap::new();
    for &(g, _, _, _) in named_quads {
        *g_counts.entry(g).or_default() += 1;
    }
    let mut summaries: Vec<(u64, u64)> = g_counts.into_iter().collect();
    summaries.sort_unstable_by_key(|&(g, _)| g);

    let params = RcicWriteParams {
        flags: 0,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 1,
        gspo_pages: 1,
        spo_digest: 11,
        gspo_digest: 22,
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
    .unwrap();
    let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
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
    let cnt = Arc::new(AtomicU64::new(0));
    let tri = FrozenTripleRun {
        handle: Arc::clone(&handle),
        spo: ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&cnt)),
        pos: ColdSection24::new(Arc::clone(&handle), meta.sections[1], Arc::clone(&cnt)),
        osp: ColdSection24::new(Arc::clone(&handle), meta.sections[2], Arc::clone(&cnt)),
        cold_len: default_triples.len(),
    };
    let gr = FrozenGraphRun {
        handle: Arc::clone(&handle),
        gspo: ColdSection32::new(Arc::clone(&handle), meta.sections[3], Arc::clone(&cnt)),
        gosp: ColdSection32::new(Arc::clone(&handle), meta.sections[4], Arc::clone(&cnt)),
        gpos: ColdSection32::new(Arc::clone(&handle), meta.sections[5], Arc::clone(&cnt)),
        cold_len: named_quads.len(),
    };
    (dst, tri, gr)
}

#[test]
fn t001_morsel_split_cold_and_hot_skewed_parity_and_corruption() {
    let dir = tempdir().unwrap();
    // 构造 2 个冷段 + 跨 127/128/129 块边界 + 热删 + 热插（默认图与具名图）
    let p1 = 10u32;
    let p2 = 11u32;
    let g_named = tid(9001);
    let mut def_r1 = Vec::new();
    let mut ng_r1 = Vec::new();
    for i in 1..=300u32 {
        def_r1.push((tid(i * 2), p1, tid(1000 + i)));
        ng_r1.push((g_named, tid(i * 2), p2, tid(2000 + i)));
    }
    let mut def_r2 = Vec::new();
    let mut ng_r2 = Vec::new();
    for i in 1..=300u32 {
        def_r2.push((tid(i * 2 + 1), p1, tid(3000 + i)));
        ng_r2.push((g_named, tid(i * 2 + 1), p2, tid(4000 + i)));
    }
    let (_p1, tri1, gr1) = build_cold_runs(dir.path(), "run1", &def_r1, &ng_r1);
    let tri1_clone_for_aba = tri1.clone();
    let (p2_path, tri2, gr2) = build_cold_runs(dir.path(), "run2", &def_r2, &ng_r2);

    let mut core = TieredTripleCore::default();
    core.install_cold_runs(vec![tri1, tri2]);
    for i in (10..=260u32).step_by(5) {
        assert!(core.try_remove(tid(i * 2), p1, tid(1000 + i)).unwrap());
    }
    for i in 1..=40u32 {
        core.try_insert(tid(5000 + i), p1, tid(6000 + i)).unwrap();
    }

    let lo = Rec24::new(p1 as u64, 0, 0);
    let hi = Rec24::new(p1 as u64, u64::MAX, u64::MAX);
    let morsels = split_tiered_range_for_test(&core, None, p1, 8, lo, hi).unwrap();
    assert!(morsels.len() >= 2, "应跨多冷块切分出 >=2 个 morsel");
    // 验证区间互不重叠且并集等于单游标全扫
    for w in morsels.windows(2) {
        assert!(w[0].hi < w[1].lo, "相邻 morsel 区间必须严格递增且互斥");
    }
    let from_morsels = drain_morsels(|m| open_triple_morsel_cursor_for_test(&core, m), &morsels);
    let expected: BTreeSet<_> = core
        .open_id_scan_cursor(None, Some(p1), None)
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap();
    assert_eq!(from_morsels, expected);

    // 具名图 Rec32 等价校验
    let mut gcore = TieredGraphCore::default();
    let mut gc = HashMap::new();
    gc.insert(g_named, 600usize);
    gcore.install_cold_runs(vec![gr1, gr2], gc.into_iter().collect());
    gcore.try_remove(g_named, tid(256), p2, tid(2128)).unwrap();
    gcore.try_insert(g_named, tid(9999), p2, tid(8888)).unwrap();
    let gmorsels = split_graph_morsels_for_test(&gcore, g_named, Some(p2), 6).unwrap();
    assert!(gmorsels.len() >= 2);
    let g_got = drain_morsels(|m| open_graph_morsel_cursor_for_test(&gcore, m), &gmorsels);
    let g_exp: BTreeSet<_> = gcore
        .open_id_scan_cursor(g_named, None, Some(p2), None)
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap();
    assert_eq!(g_got, g_exp);

    // 纯热倾斜键空间（0x0000.. 字典 + 0xB000.. 内联，>= 5000 条）包络自适应二分均衡切分
    let mut hot_core = TieredTripleCore::default();
    for i in 1..=2600u32 {
        hot_core.try_insert(tid(i), p1, tid(10_000 + i)).unwrap();
    }
    for i in 1..=2600i64 {
        let inline_id = encode_inline_i64(i).unwrap();
        hot_core
            .try_insert(inline_id, p1, tid(20_000 + i as u32))
            .unwrap();
    }
    let skewed_morsels = split_tiered_range_for_test(&hot_core, None, p1, 8, lo, hi).unwrap();
    assert!(
        skewed_morsels.len() >= 4,
        "纯热倾斜大树收缩包络后应均匀切分 >=4 块，实际={}",
        skewed_morsels.len()
    );
    let hot_got = drain_morsels(
        |m| open_triple_morsel_cursor_for_test(&hot_core, m),
        &skewed_morsels,
    );
    let hot_exp: BTreeSet<_> = hot_core
        .open_id_scan_cursor(None, Some(p1), None)
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap();
    assert_eq!(hot_got, hot_exp);

    // 目录篡改：非单调与 [0,0,0,0] first_key 在 split_id_scan_morsels 必返 Corruption（跳过 footer crc 重用原 meta 直接触发目录读校验）
    let reg = ColdRegion::open(&p2_path, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let pos_sec = meta.sections[SectionKind::Pos as usize];
    assert!(pos_sec.block_count >= 2);
    let dir1_off = pos_sec.dir_off as usize + RCIC_DIR24_SIZE;
    let check_bad_dir = |name: &str, bytes: Vec<u8>, seq: u64| {
        let path = dir.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        let creg = ColdRegion::open(&path, ColdReadMode::InMemory, 0).unwrap();
        let ch = Arc::new(ColdSegmentHandle::new(
            path,
            creg,
            bytes.len() as u64,
            false,
            0,
            seq,
            false,
        ));
        let mut tcore = TieredTripleCore::default();
        tcore.install_cold_runs(vec![FrozenTripleRun {
            handle: Arc::clone(&ch),
            spo: ColdSection24::new(
                Arc::clone(&ch),
                meta.sections[0],
                Arc::new(AtomicU64::new(0)),
            ),
            pos: ColdSection24::new(
                Arc::clone(&ch),
                meta.sections[1],
                Arc::new(AtomicU64::new(0)),
            ),
            osp: ColdSection24::new(
                Arc::clone(&ch),
                meta.sections[2],
                Arc::new(AtomicU64::new(0)),
            ),
            cold_len: 300,
        }]);
        let err = split_tiered_range_for_test(&tcore, None, p1, 8, lo, hi).unwrap_err();
        assert!(matches!(err, StorageError::Corruption(_)));
    };
    let mut bad_zero = std::fs::read(&p2_path).unwrap();
    bad_zero[dir1_off..dir1_off + 24].fill(0);
    check_bad_dir("bad_zero.rci", bad_zero, 2);
    let mut bad_mono = std::fs::read(&p2_path).unwrap();
    let dir0_off = pos_sec.dir_off as usize;
    let dir0_key = bad_mono[dir0_off..dir0_off + 24].to_vec();
    bad_mono[dir1_off..dir1_off + 24].copy_from_slice(&dir0_key);
    check_bad_dir("bad_mono.rci", bad_mono, 3);

    // ColdProbeCache 防移动 ABA + CRC 损坏 Fail-Closed 测试
    let mut cache = ColdProbeCache24::new();
    let probe_s = tid(2);
    let mut out1 = Vec::new();
    probe_spo_section_with_cache(&mut cache, &tri1_clone_for_aba.spo, p1, probe_s, &mut out1)
        .unwrap();
    let (p3_path, tri3, _) =
        build_cold_runs(dir.path(), "run3_aba", &[(tid(2), p1, tid(99_999))], &[]);
    let moved_sec = Box::new(tri3.spo);
    let mut out2 = Vec::new();
    probe_spo_section_with_cache(&mut cache, &moved_sec, p1, probe_s, &mut out2).unwrap();
    assert_eq!(out2, vec![tid(99_999)]);
    let stack_sec = *moved_sec;
    let mut out3 = Vec::new();
    probe_spo_section_with_cache(&mut cache, &stack_sec, p1, probe_s, &mut out3).unwrap();
    assert_eq!(out3, vec![tid(99_999)]);
    // 篡改 cold 数据块 CRC 必返回 Corruption
    let reg3 = ColdRegion::open(&p3_path, ColdReadMode::InMemory, 0).unwrap();
    let meta3 = read_and_validate_rcic_meta(&reg3).unwrap();
    let mut bad_crc = std::fs::read(&p3_path).unwrap();
    let spo_off = meta3.sections[SectionKind::Spo as usize].data_off as usize;
    bad_crc[spo_off + 2] ^= 0x5A;
    let crc_path = dir.path().join("bad_crc.rci");
    std::fs::write(&crc_path, &bad_crc).unwrap();
    let creg = ColdRegion::open(&crc_path, ColdReadMode::InMemory, 0).unwrap();
    let cmeta = read_and_validate_rcic_meta(&creg).unwrap();
    let ch = Arc::new(ColdSegmentHandle::new(
        crc_path,
        creg,
        bad_crc.len() as u64,
        false,
        0,
        4,
        false,
    ));
    let csec = ColdSection24::new(
        Arc::clone(&ch),
        cmeta.sections[0],
        Arc::new(AtomicU64::new(0)),
    );
    let mut c_out = Vec::new();
    let cerr =
        probe_spo_section_with_cache(&mut cache, &csec, p1, probe_s, &mut c_out).unwrap_err();
    assert!(matches!(cerr, StorageError::Corruption(_)));

    let _ = (core, hot_core);
}

#[test]
fn t001_morsel_split_multi_cold_and_hot_balanced() {
    let (dir, p1) = (tempdir().unwrap(), 10u32);
    let runs: Vec<FrozenTripleRun> = (0..3u32)
        .map(|k| {
            let rows: Vec<_> = (1..=300u32)
                .map(|i| (tid(k * 1000 + i), p1, tid(10_000 + k * 1000 + i)))
                .collect();
            build_cold_runs(dir.path(), &format!("mc_{k}"), &rows, &[]).1
        })
        .collect();
    let mut core = TieredTripleCore::default();
    core.install_cold_runs(runs);
    for i in 1..=4200u32 {
        core.try_insert(tid(50_000 + i), p1, tid(90_000 + i))
            .unwrap();
    }
    let lo = Rec24::new(p1 as u64, 0, 0);
    let hi = Rec24::new(p1 as u64, u64::MAX, u64::MAX);
    let morsels = split_tiered_range_for_test(&core, None, p1, 16, lo, hi).unwrap();
    assert!(morsels.len() >= 8);
    assert!(morsels.windows(2).all(|w| w[0].hi < w[1].lo));
    let mut buf = [(0u64, 0u32, 0u64); MORSEL_BATCH_CAP];
    let (mut counts, mut got) = (Vec::new(), BTreeSet::new());
    for m in &morsels {
        let (mut cur, mut cnt) = (open_triple_morsel_cursor_for_test(&core, m), 0usize);
        loop {
            let n = cur.fill_batch(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            cnt += n;
            for &r in &buf[..n] {
                assert!(got.insert(r));
            }
        }
        counts.push(cnt);
    }
    let max_c = *counts.iter().max().unwrap();
    assert_eq!(got.len(), 5100);
    assert!(max_c < got.len() / 3, "max={max_c}, counts={counts:?}");
    let exp = core
        .open_id_scan_cursor(None, Some(p1), None)
        .collect::<Result<BTreeSet<_>, _>>()
        .unwrap();
    assert_eq!(got, exp);
}

#[test]
fn t001_fill_batch_rejects_u32_predicate_overflow() {
    let mut cur = make_overflow_test_cursor();
    let mut buf = [(0u64, 0u32, 0u64); MORSEL_BATCH_CAP];
    let err = cur.fill_batch(&mut buf).unwrap_err();
    assert!(matches!(err, StorageError::Corruption(_)));
}

#[test]
fn t001_disk_handle_batch_probes_corruption_and_snapshot_retirement() {
    let dir = tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        cold_freeze_threshold: 100,
        cold_read_mode: ColdReadMode::Paged,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 77, opts).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for s in 1..=260u32 {
            // 1:0 / 1:1 / 1:N（s==5 有 160 条，跨 128 冷块）
            let rep = if s == 5 {
                160
            } else if s % 7 == 0 {
                0
            } else {
                1 + (s % 3)
            };
            for k in 0..rep {
                tx.insert(&Quad::triple(
                    iri_term(&format!("urn:s:{s}")),
                    pred_nn("rel"),
                    int_term((s * 1000 + k) as i64),
                ))
                .unwrap();
            }
            if s <= 20 {
                tx.insert(&Quad {
                    g: Some(NamedNode::new("urn:g:1")),
                    s: iri_term(&format!("urn:s:{s}")),
                    p: pred_nn("rel"),
                    o: iri_term(&format!("urn:no:{s}")),
                })
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    assert!(ds.cold_memory_stats().default_cold_run_count >= 1);
    // 再补充热增删
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri_term("urn:s:5"),
            pred_nn("rel"),
            int_term(999_999),
        ))
        .unwrap();
        tx.remove(&Quad::triple(
            iri_term("urn:s:5"),
            pred_nn("rel"),
            int_term(5000),
        ))
        .unwrap();
        tx.commit().unwrap();
    }

    // MemoryGraph 默认必须返回 None
    let mem = MemoryDataset::new(0);
    assert!(mem
        .default_graph()
        .unwrap()
        .parallel_read_handle()
        .is_none());

    let g = ds.default_graph().unwrap();
    let handle = g
        .parallel_read_handle()
        .expect("DiskGraph must return NativeReadHandle");

    let p_id = match handle
        .resolve_term_id(&Term::NamedNode(pred_nn("rel")))
        .unwrap()
    {
        Some(id) => id,
        None => panic!("rel missing"),
    };
    let p_ord = (p_id & 0xFFFF_FFFF) as u32;
    assert_eq!(handle.pred_ord_to_term_id(p_ord).unwrap(), Some(p_id));

    // 乱序 + 重复键 probe_spo_batch
    let probe_subjects = vec![10u32, 5, 7, 10, 14, 1, 5];
    let mut s_ids = Vec::new();
    for s in &probe_subjects {
        s_ids.push(
            handle
                .resolve_term_id(&iri_term(&format!("urn:s:{s}")))
                .unwrap()
                .unwrap(),
        );
    }
    let mut got_pairs = Vec::new();
    handle
        .probe_spo_batch(DEFAULT_GRAPH, p_ord, &s_ids, &mut got_pairs)
        .unwrap();

    let mut exp_pairs = Vec::new();
    for (idx, &sid) in s_ids.iter().enumerate() {
        let s_term = handle.decode_term_id(sid).unwrap().unwrap();
        let mut vals = Vec::new();
        for o in g
            .open_subject_pred_object_id_cursor(DEFAULT_GRAPH, p_ord, sid)
            .unwrap()
        {
            vals.push(o.unwrap());
        }
        for v in vals {
            exp_pairs.push((idx as u16, v));
        }
        let _ = s_term;
    }
    assert_eq!(got_pairs, exp_pairs);

    // 具名图 probe_ops_batch + contains_batch
    let g1_id = match g.resolve_graph_id(Some(&NamedNode::new("urn:g:1"))) {
        rena_storage::ResolvedGraphId::Found(id) => id,
        _ => panic!("g1 missing"),
    };
    let o_ids: Vec<u64> = (1..=6u32)
        .map(|i| {
            handle
                .resolve_term_id(&iri_term(&format!("urn:no:{i}")))
                .unwrap()
                .unwrap()
        })
        .collect();
    let mut ops_got = Vec::new();
    handle
        .probe_ops_batch(g1_id, p_ord, &[o_ids[4], o_ids[1], o_ids[4]], &mut ops_got)
        .unwrap();
    assert_eq!(ops_got.len(), 3);
    assert_eq!(ops_got[0].0, 0);
    assert_eq!(ops_got[1].0, 1);
    assert_eq!(ops_got[2].0, 2);
    assert_eq!(ops_got[0].1, ops_got[2].1);

    let mut hits = Vec::new();
    handle
        .contains_batch(
            g1_id,
            p_ord,
            &[(ops_got[0].1, o_ids[4]), (ops_got[0].1, o_ids[0])],
            &mut hits,
        )
        .unwrap();
    assert_eq!(hits, vec![0]);

    // 快照退休验证：open_with_read_root_tracking + 持有/释放 NativeReadHandle
    let dir2 = tempdir().unwrap();
    let ds2 = DiskDataset::open_with_read_root_tracking(dir2.path(), 88).unwrap();
    {
        let mut tx = ds2.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri_term("urn:r:1"),
            pred_nn("p"),
            iri_term("urn:o:1"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let g_old = ds2.default_graph().unwrap();
    let h_old = g_old.parallel_read_handle().unwrap();
    {
        let mut tx = ds2.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri_term("urn:r:2"),
            pred_nn("p"),
            iri_term("urn:o:2"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(ds2.read_root_cohort().unwrap().root_count(), 2);
    // 模拟 SelectRowStream 先释放流/Handle 再释放 Graph
    drop(h_old);
    drop(g_old);
    let cohort = ds2.read_root_cohort().unwrap();
    assert_eq!(cohort.root_count(), 1);
    assert!(cohort.actual_arc_retirements() >= 1);
}
