//! Issue `#224`（Wave A · `RENA-STORE-I224-01`）冷块解码缓存扫描抵抗、预算软顶与驻留明细回归。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::bulk_load::{bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify};
use rena_storage::cold::block_cache::{BlockCacheKey, ColdBlockCache};
use rena_storage::cold::format::{read_and_validate_rcic_meta, RcicWriteParams, SectionKind};
use rena_storage::cold::region::{ColdRegion, ColdSegmentHandle};
use rena_storage::cold::view::ColdSection24;
use rena_storage::cold::writer::write_rcic_from_sorted;
use rena_storage::cold::{
    ColdReadMode, ColdRuntimeCounters, COLD_SCAN_BYPASS_BLOCKS, COLD_SCAN_TWO_HIT_MAX_BLOCKS,
};
use rena_storage::index::Rec24;
use rena_storage::memory_budget::DEFAULT_DERIVED_COLD_CACHE_CAP_MB;
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, MemoryBudgetOverrides, MemoryBudgetPlan,
    StorageError, DEFAULT_GRAPH,
};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use tempfile::tempdir;

fn build_spo_rci(dir: &Path, name: &str, count: u64) -> PathBuf {
    let tmp = dir.join(format!("{name}.tmp"));
    let dst = dir.join(format!("{name}.rci"));
    let spo: Vec<Rec24> = (1..=count).map(|s| Rec24::new(s, 1, s + 10_000)).collect();
    let mut pos: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    pos.sort_unstable();
    let mut osp: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.c, r.a, r.b)).collect();
    osp.sort_unstable();
    let params = RcicWriteParams {
        flags: 0,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 1,
        gspo_pages: 0,
        spo_digest: 1,
        gspo_digest: 0,
    };
    write_rcic_from_sorted(
        &tmp,
        &dst,
        &params,
        spo.len() as u64,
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
    dst
}

fn open_spo_section(
    path: &Path,
    cache: Arc<ColdBlockCache>,
) -> (ColdSection24, Arc<ColdSegmentHandle>) {
    let reg = ColdRegion::open(path, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let flen = std::fs::metadata(path).unwrap().len();
    let handle = Arc::new(
        ColdSegmentHandle::new(path.to_path_buf(), reg, flen, false, 0, 1, false)
            .with_block_cache(cache),
    );
    let sec = ColdSection24::new(
        Arc::clone(&handle),
        meta.sections[SectionKind::Spo as usize],
        Arc::new(AtomicU64::new(0)),
    );
    (sec, handle)
}

#[test]
fn t1_memory_budget_15360_caps_derived_cold_cache_and_honors_override() {
    let p64 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(64),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(p64.cold_cache_max_mb, (p64.pool_mb * 10 / 100).max(1));

    let p512 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(512),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(p512.cold_cache_max_mb, p512.pool_mb * 10 / 100);

    let p1280 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(1_280),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(p1280.cold_cache_max_mb, p1280.pool_mb * 10 / 100);

    let p15360 = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(15_360),
        ..Default::default()
    })
    .unwrap();
    assert!(!p15360.over_budget);
    assert_eq!(p15360.cold_cache_max_mb, DEFAULT_DERIVED_COLD_CACHE_CAP_MB);

    let p15360_ov = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(15_360),
        cold_cache_max_mb: Some(512),
        ..Default::default()
    })
    .unwrap();
    assert!(!p15360_ov.over_budget);
    assert_eq!(p15360_ov.cold_cache_max_mb, 512);

    let dir_mem = tempdir().unwrap();
    let ds_mem = DiskDataset::open_with_options(
        dir_mem.path(),
        1,
        DiskOptions {
            cold_read_mode: ColdReadMode::InMemory,
            ..DiskOptions::default().with_memory_budget(&p15360)
        },
    )
    .unwrap();
    let st_mem = ds_mem.cold_memory_stats();
    assert_eq!(st_mem.decoded_cache_bytes, 0);
    assert_eq!(
        st_mem.decoded_cache_cap_bytes,
        DEFAULT_DERIVED_COLD_CACHE_CAP_MB * 1024 * 1024
    );

    let dir_paged = tempdir().unwrap();
    let ds_paged = DiskDataset::open_with_options(
        dir_paged.path(),
        1,
        DiskOptions {
            cold_read_mode: ColdReadMode::Paged,
            ..DiskOptions::default().with_memory_budget(&p15360)
        },
    )
    .unwrap();
    let st_paged = ds_paged.cold_memory_stats();
    assert_eq!(st_paged.decoded_cache_bytes, 0);
    assert_eq!(
        st_paged.decoded_cache_cap_bytes,
        (DEFAULT_DERIVED_COLD_CACHE_CAP_MB * 1024 * 1024) / 2
    );
}

#[test]
fn t2_three_tier_scan_admission_short_direct_medium_two_hit() {
    let dir = tempdir().unwrap();
    let total = 12_800u64; // 100 块（在 16 MiB 缓存 total_blocks=4096 下 medium_cap=512，属 TwoHit）
    let rci = build_spo_rci(dir.path(), "scan_resist", total);
    let cache = Arc::new(ColdBlockCache::new(16 * 1024 * 1024));
    let (sec, _h) = open_spo_section(&rci, Arc::clone(&cache));
    assert!(sec.desc.block_count > COLD_SCAN_BYPASS_BLOCKS);

    let lo = Rec24::new(0, 0, 0);
    let hi = Rec24::new(u64::MAX, u64::MAX, u64::MAX);

    // 第 1 次中等扫描：仅记录幽灵指纹，绝不污染缓存（resident_bytes == 0）
    let asc: Vec<Rec24> = sec.iter_range(lo, hi, false).map(Result::unwrap).collect();
    assert_eq!(asc.len() as u64, total);
    assert_eq!(asc.first().unwrap().a, 1);
    assert_eq!(asc.last().unwrap().a, total);
    assert_eq!(cache.resident_bytes(), 0);
    assert_eq!(cache.decode_miss_count(), sec.desc.block_count);

    // 第 2 次中等扫描：触发 2-hit 幽灵门卫晋升入缓存
    let desc: Vec<Rec24> = sec.iter_range(lo, hi, true).map(Result::unwrap).collect();
    assert_eq!(desc.len() as u64, total);
    assert_eq!(desc.first().unwrap().a, total);
    assert_eq!(desc.last().unwrap().a, 1);
    let cached_after_second = cache.resident_bytes();
    assert!(cached_after_second > 0);
    assert_eq!(cache.decode_miss_count(), sec.desc.block_count * 2);

    // 第 3 次中等扫描：全部暖命中，零新增 decode miss
    let asc2: Vec<Rec24> = sec.iter_range(lo, hi, false).map(Result::unwrap).collect();
    assert_eq!(asc2.len() as u64, total);
    assert_eq!(cache.resident_bytes(), cached_after_second);
    assert_eq!(cache.decode_miss_count(), sec.desc.block_count * 2);

    // 独立缓存验证短范围（10 块 <= 64）与点查保持 1-hit 直入缓存
    let short_cache = Arc::new(ColdBlockCache::new(16 * 1024 * 1024));
    let (short_sec, _hs) = open_spo_section(&rci, Arc::clone(&short_cache));
    let short_lo = Rec24::new(1, 0, 0);
    let short_hi = Rec24::new(1_280, u64::MAX, u64::MAX);
    let short1: Vec<Rec24> = short_sec
        .iter_range(short_lo, short_hi, false)
        .map(Result::unwrap)
        .collect();
    assert_eq!(short1.len(), 1_280);
    let cached_after_short = short_cache.resident_bytes();
    assert!(cached_after_short > 0);
    assert!(short_sec.contains(&Rec24::new(500, 1, 10_500)).unwrap());
    let misses_after_short = short_cache.decode_miss_count();

    let short2: Vec<Rec24> = short_sec
        .iter_range(short_lo, short_hi, false)
        .map(Result::unwrap)
        .collect();
    assert_eq!(short2.len(), 1_280);
    assert!(short_sec.contains(&Rec24::new(500, 1, 10_500)).unwrap());
    assert_eq!(short_cache.decode_miss_count(), misses_after_short);

    // 单次长扫描复用已缓存 10 块，其余 90 块仅记录幽灵指纹不写入缓存
    let mixed: Vec<Rec24> = short_sec
        .iter_range(lo, hi, false)
        .map(Result::unwrap)
        .collect();
    assert_eq!(mixed.len() as u64, total);
    assert_eq!(short_cache.resident_bytes(), cached_after_short);
    assert_eq!(
        short_cache.decode_miss_count(),
        misses_after_short + (short_sec.desc.block_count - 10)
    );
}

#[test]
fn t5_giant_scan_permanently_bypasses_and_crc_error_never_warms_ghost() {
    let dir = tempdir().unwrap();
    // 1 MiB 缓存：total_blocks = 256, medium_cap = (256/8).min(4096).max(64) = 64；200 块 > 64 须永久旁路
    let giant_total = 25_600u64;
    let giant_rci = build_spo_rci(dir.path(), "giant", giant_total);
    let small_cache = Arc::new(ColdBlockCache::new(1024 * 1024));
    assert_eq!(small_cache.total_blocks(), 256);
    let (gsec, _hg) = open_spo_section(&giant_rci, Arc::clone(&small_cache));
    assert_eq!(gsec.desc.block_count, 200);
    let lo = Rec24::new(0, 0, 0);
    let hi = Rec24::new(u64::MAX, u64::MAX, u64::MAX);
    for desc in [false, true, false] {
        let rows: Vec<Rec24> = gsec.iter_range(lo, hi, desc).map(Result::unwrap).collect();
        assert_eq!(rows.len() as u64, giant_total);
        assert_eq!(small_cache.resident_bytes(), 0);
    }
    assert_eq!(small_cache.decode_miss_count(), gsec.desc.block_count * 3);

    // 坏块 CRC 失败两次后恢复字节：绝不得预热幽灵门卫导致第 1 次合法读取直接入缓存
    let total = 12_800u64; // 100 块 -> TwoHit
    let bad_rci = build_spo_rci(dir.path(), "crc_ghost", total);
    let cache = Arc::new(ColdBlockCache::new(16 * 1024 * 1024));
    let (sec_probe, _hp) = open_spo_section(&bad_rci, Arc::clone(&cache));
    let corrupt_off = sec_probe.desc.data_off;
    drop(_hp);
    drop(sec_probe);
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&bad_rci)
        .unwrap();
    let mut orig = [0u8; 1];
    f.seek(SeekFrom::Start(corrupt_off)).unwrap();
    f.read_exact(&mut orig).unwrap();
    f.seek(SeekFrom::Start(corrupt_off)).unwrap();
    f.write_all(&[orig[0] ^ 0xFF]).unwrap();
    f.sync_all().unwrap();
    let (sec_bad, hb) = open_spo_section(&bad_rci, Arc::clone(&cache));
    let bad_uid = hb.segment_uid;
    for _ in 0..2 {
        let err: Result<Vec<_>, _> = sec_bad.iter_range(lo, hi, false).collect();
        assert!(matches!(err, Err(StorageError::Corruption(_))));
        assert_eq!(cache.resident_bytes(), 0);
    }
    // 同一 segment_uid 的坏块绝不得已写入幽灵门卫
    assert!(!cache
        .touch_ghost_for_admit(BlockCacheKey {
            segment_uid: bad_uid,
            section_kind: SectionKind::Spo as u8,
            blk_idx: 0,
        })
        .unwrap());
    drop(hb);
    drop(sec_bad);
    f.seek(SeekFrom::Start(corrupt_off)).unwrap();
    f.write_all(&orig).unwrap();
    f.sync_all().unwrap();
    // 恢复后首扫（不同 segment_uid，使用同一 cache）仍不得命中幽灵表
    let (sec_ok, _ho) = open_spo_section(&bad_rci, Arc::clone(&cache));
    let ok_rows: Vec<Rec24> = sec_ok
        .iter_range(lo, hi, false)
        .map(Result::unwrap)
        .collect();
    assert_eq!(ok_rows.len() as u64, total);
    assert_eq!(cache.resident_bytes(), 0);
}

#[test]
fn t3_long_scan_and_raw_stats_do_not_pollute_cache_and_fail_closed_on_crc() {
    let dir = tempdir().unwrap();
    // 构造 10,000 条（79 块 > 64）验证 raw_stats() 与长范围全扫零污染解码缓存。
    let nt_path = dir.path().join("stats_10k.nt");
    {
        let mut buf = String::with_capacity(10_000 * 64);
        for i in 0..10_000u64 {
            buf.push_str(&format!(
                "<https://ex.dev/s/{i}> <https://ex.dev/p/{}> <https://ex.dev/o/{}> .\n",
                i % 5,
                i % 200
            ));
        }
        std::fs::write(&nt_path, buf).unwrap();
    }
    let db_dir = dir.path().join("db");
    let report = bulk_load_v8(BulkLoadConfig {
        dir: db_dir.clone(),
        inputs: vec![nt_path],
        format: BulkLoadFormat::NTriples,
        tenant: 1,
        memory_budget_mb: 128,
        threads: 2,
        inline_scalars: true,
        enable_ifa: false,
        verify: BulkLoadVerify::Fast,
        temp_dir: None,
    })
    .unwrap();
    assert_eq!(report.unique_default_triples, 10_000);

    let ds = DiskDataset::open_with_options(
        &db_dir,
        1,
        DiskOptions {
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Paged,
            cold_cache_max_bytes: 16 * 1024 * 1024,
            enable_ifa: false,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let stats = ds.default_graph().unwrap().raw_stats().unwrap();
    let sum: u64 = stats
        .default_graph
        .per_predicate
        .values()
        .map(|p| p.total)
        .sum();
    assert_eq!(sum, 10_000);
    let cold_st = ds.cold_memory_stats();
    assert_eq!(cold_st.decoded_cache_bytes, 0);
    assert!(cold_st.block_decode_count > 0);

    // 破坏冷块体字节后，长范围旁路路径必须严格返回 Err(StorageError::Corruption(_)) 且零污染缓存。
    let rci = build_spo_rci(dir.path(), "corrupt_long", 12_800);
    let tmp_reg = ColdRegion::open(&rci, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&tmp_reg).unwrap();
    let spo_desc = meta.sections[SectionKind::Spo as usize];
    let corrupt_off = spo_desc.data_off;
    drop(tmp_reg);
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&rci)
            .unwrap();
        let mut orig = [0u8; 1];
        f.seek(SeekFrom::Start(corrupt_off)).unwrap();
        f.read_exact(&mut orig).unwrap();
        f.seek(SeekFrom::Start(corrupt_off)).unwrap();
        f.write_all(&[orig[0] ^ 0xFF]).unwrap();
        f.sync_all().unwrap();
    }
    let cache = Arc::new(ColdBlockCache::new(16 * 1024 * 1024));
    let (sec, _h) = open_spo_section(&rci, Arc::clone(&cache));
    let res: Result<Vec<Rec24>, StorageError> = sec
        .iter_range(
            Rec24::new(0, 0, 0),
            Rec24::new(u64::MAX, u64::MAX, u64::MAX),
            false,
        )
        .collect();
    assert!(matches!(res, Err(StorageError::Corruption(_))));
    assert_eq!(cache.resident_bytes(), 0);
    let _ = ColdRuntimeCounters::with_cache_bytes(0);
}

#[test]
fn t4_simulated_large_budget_serve_cache_residency_breakdown() {
    let dir = tempdir().unwrap();
    let nt_path = dir.path().join("star_200k.nt");
    let subjects = 20_000u64;
    let preds = 10u64;
    {
        let mut f =
            std::io::BufWriter::with_capacity(256 * 1024, std::fs::File::create(&nt_path).unwrap());
        for s in 0..subjects {
            for p in 0..preds {
                if p == 9 {
                    writeln!(
                        f,
                        "<https://ex.dev/item/{s}> <https://ex.dev/p/desc> \"long-description-payload-item-{s}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\" ."
                    )
                    .unwrap();
                } else {
                    writeln!(
                        f,
                        "<https://ex.dev/item/{s}> <https://ex.dev/p/{p}> <https://ex.dev/val/{p}/{}> .",
                        (s * 17 + p) % 5_000
                    )
                    .unwrap();
                }
            }
        }
        f.flush().unwrap();
    }
    let db_dir = dir.path().join("db");
    let report = bulk_load_v8(BulkLoadConfig {
        dir: db_dir.clone(),
        inputs: vec![nt_path],
        format: BulkLoadFormat::NTriples,
        tenant: 1,
        memory_budget_mb: 256,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Fast,
        temp_dir: None,
    })
    .unwrap();
    assert_eq!(report.unique_default_triples, subjects * preds);

    let plan = MemoryBudgetPlan::resolve(MemoryBudgetOverrides {
        memory_budget_mb: Some(15_360),
        ..Default::default()
    })
    .unwrap();
    let ds = DiskDataset::open_with_options(
        &db_dir,
        1,
        DiskOptions {
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Auto,
            enable_ifa: true,
            ..DiskOptions::default().with_memory_budget(&plan)
        },
    )
    .unwrap();
    let g = ds.default_graph().unwrap();
    let _stats = g.raw_stats().unwrap();

    // 模拟 WD_C3 风格大范围扫描 + 批量解码
    let mut scan_count = 0usize;
    let mut o_ids = Vec::with_capacity(50_000);
    for q in g
        .open_id_scan_cursor(DEFAULT_GRAPH, None, None, None)
        .unwrap()
    {
        let (_s, _p, o) = q.unwrap();
        scan_count += 1;
        if o_ids.len() < 50_000 {
            o_ids.push(o);
        }
    }
    assert_eq!(scan_count, (subjects * preds) as usize);

    // 模拟短点查（应当命中并驻留热缓存）
    let probe_s = Term::NamedNode(NamedNode::new("https://ex.dev/item/42"));
    let probe_rows: Vec<Quad> = g.quads(Some(&probe_s), None, None).collect();
    assert_eq!(probe_rows.len(), preds as usize);

    // 模拟批量解码
    let mut decoded = vec![None; 512];
    for chunk in o_ids.chunks(512) {
        let dst = &mut decoded[..chunk.len()];
        ds.debug_nodes().decode_term_ids_batch(chunk, dst).unwrap();
    }

    let cs = ds.cold_memory_stats();
    let ns = ds.node_memory_stats().unwrap();
    println!(
        "CACHE_BREAKDOWN mode={:?} decoded_cache={}/{} B paged_cache={} B block_decodes={} strings_cache={}/{} B page_cache={}/{} B decode_memo={}/{} B fwd_cache={} B str_ix_cache={} B",
        cs.active_read_mode,
        cs.decoded_cache_bytes,
        cs.decoded_cache_cap_bytes,
        cs.paged_cache_bytes,
        cs.block_decode_count,
        ns.strings_cache_bytes,
        ns.strings_cache_cap_bytes,
        ns.page_cache_bytes,
        ns.page_cache_cap_bytes,
        ns.decode_memo_bytes,
        ns.decode_memo_cap_bytes,
        ns.forward_cache_bytes,
        ns.str_index_cache_bytes,
    );
    assert!(cs.decoded_cache_bytes <= cs.decoded_cache_cap_bytes);
    assert!(cs.decoded_cache_cap_bytes <= DEFAULT_DERIVED_COLD_CACHE_CAP_MB * 1024 * 1024);
}

#[test]
fn t6_cap_256mb_two_hit_cap_4096_and_direct_survives_two_hit_pressure() {
    assert_eq!(DEFAULT_DERIVED_COLD_CACHE_CAP_MB, 256);
    assert_eq!(COLD_SCAN_TWO_HIT_MAX_BLOCKS, 4_096);
    let c_256m = ColdBlockCache::new(DEFAULT_DERIVED_COLD_CACHE_CAP_MB * 1024 * 1024);
    assert_eq!(c_256m.total_blocks(), 65_536);

    let dir = tempdir().unwrap();
    // 1,280 块（256 块 Direct 热区 + 1,024 块不相交 TwoHit 洪峰 > 4 MiB 缓存 1,024 块上限，强制触发真实跨分片驱逐）
    let total = 163_840u64;
    let rci = build_spo_rci(dir.path(), "direct_vs_two_hit", total);
    let cache = Arc::new(ColdBlockCache::new(4 * 1024 * 1024));
    assert_eq!(cache.total_blocks(), 1_024);
    let (sec, _h) = open_spo_section(&rci, Arc::clone(&cache));
    assert_eq!(sec.desc.block_count, 1_280);

    let exact_key = |s: u64| Rec24::new(s, 1, s + 10_000);

    // 预热前 256 块（4 段各精确 64 块 span==64 走 Direct），连扫 2 轮使其经 get() 饱和至 MAX_REF_CNT = 3
    for _round in 0..2 {
        for seg in 0..4u64 {
            let lo = exact_key(seg * 8_192 + 1);
            let hi = exact_key((seg + 1) * 8_192);
            let rows: Vec<Rec24> = sec.iter_range(lo, hi, false).map(Result::unwrap).collect();
            assert_eq!(rows.len(), 8_192);
        }
    }
    let warmup_misses = cache.decode_miss_count();
    assert!(
        (256..=272).contains(&warmup_misses),
        "unexpected warmup misses: {warmup_misses}"
    );

    // 在完全不相交的后 1,024 块上切分 8 个精确 128 块（span==128 == medium_cap）TwoHit 窗口，每窗连扫 2 次触发幽灵晋升与跨分片淘汰
    for win in 0..8u64 {
        let base = 32_768 + win * 16_384;
        let lo = exact_key(base + 1);
        let hi = exact_key(base + 16_384);
        for _ in 0..2 {
            let rows: Vec<Rec24> = sec.iter_range(lo, hi, false).map(Result::unwrap).collect();
            assert_eq!(rows.len(), 16_384);
            assert!(cache.resident_bytes() <= cache.max_bytes());
        }
    }
    let misses_after_scan = cache.decode_miss_count();
    assert_eq!(misses_after_scan, warmup_misses + 1_024 * 2);
    // 确认 TwoHit 实际晋升填满大部分分片（Rec24 每块 3,072 B，> 800 块驻留 > 2.4 MiB 且 <= 4 MiB）
    assert!(cache.resident_bytes() > 2_400_000 && cache.resident_bytes() <= cache.max_bytes());

    // 重读前 256 块热区：验证 view.rs 优先级接线确实保护 Direct 热块
    // （Poisson(λ=4) 下每槽 4 块、单分片撞入 >=6 个 TwoHit 概率约 21.5%，实测 45/256 ≈ 82.4% 存活率；
    // 无优先级 1-bit CLOCK 基线期望 miss 高达 ~125..165/256，< 80 留足安全裕量且强力拦截回归）
    for seg in 0..4u64 {
        let lo = exact_key(seg * 8_192 + 1);
        let hi = exact_key((seg + 1) * 8_192);
        let rows: Vec<Rec24> = sec.iter_range(lo, hi, false).map(Result::unwrap).collect();
        assert_eq!(rows.len(), 8_192);
    }
    let reprobe_misses = cache.decode_miss_count() - misses_after_scan;
    println!("T6_REPROBE_MISSES={reprobe_misses}/256 misses_after_scan={misses_after_scan}");
    assert!(
        reprobe_misses < 80,
        "Direct hot blocks unexpectedly evicted under disjoint TwoHit pressure: {reprobe_misses}/256"
    );
}
