//! Issue `#214`（`RENA-STORE-I214-01..05`）离线极速装载 `v8` 回归与契约测试集。

use rena_storage::{
    bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify, DiskDataset, DiskOptions,
    VerifyOnOpenMode,
};
use std::path::Path;

fn assert_no_tmp_entries(dir: &Path, ctx: &str) {
    for ent in std::fs::read_dir(dir).unwrap() {
        let name = ent.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp") && !name.starts_with(".bulk_load_tmp_"),
            "{ctx}: unexpected leftover temp entry {name}"
        );
    }
}

#[test]
fn separate_temp_dir_emits_all_five_cold_segments_cleanly_with_phase_timings() {
    let tmp_root = tempfile::tempdir().unwrap();
    let out_root = tempfile::tempdir().unwrap();
    let input_path = tmp_root.path().join("all_segments.nq");
    let out_dir = out_root.path().join("db");
    let spill_dir = tmp_root.path().join("spill");

    let mut body = String::new();
    // 稠密主语 >= 51 条出边触发 cold_dense_c1_1.rds
    for i in 0..60u32 {
        body.push_str(&format!(
            "<http://ex.org/dense> <http://ex.org/p/{i}> \"v{i}\" .\n"
        ));
    }
    // 具名图
    body.push_str("<http://ex.org/ns> <http://ex.org/np> \"nv\" <http://ex.org/g1> .\n");
    // RDF 1.2 TripleTerm + rdf:reifies 触发 .rtt 与 .rrx
    body.push_str(
        "<http://ex.org/c1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
         <<( <http://ex.org/a> <http://ex.org/b> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> )>> .\n",
    );
    std::fs::write(&input_path, body).unwrap();

    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out_dir.clone(),
        inputs: vec![input_path],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 64,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: Some(spill_dir.clone()),
    })
    .unwrap();

    assert_eq!(rep.unique_default_triples, 61);
    assert_eq!(rep.unique_named_quads, 1);
    assert!(rep.triple_terms >= 1);
    for seg in [
        "cold_dict_c1_1.rdi",
        "cold_tt_c1_1.rtt",
        "cold_ix_c1_1.rci",
        "cold_rix_c1_1.rrx",
        "cold_dense_c1_1.rds",
    ] {
        assert!(out_dir.join(seg).exists(), "missing cold segment {seg}");
    }
    assert_no_tmp_entries(&out_dir, "target dir");
    assert_no_tmp_entries(&spill_dir, "spill dir");

    let pt = rep.phase_timings;
    assert!(
        pt.ingest_ms + pt.dict_emit_ms + pt.index_emit_ms + pt.verify_ms
            <= rep.elapsed_ms.saturating_add(16),
        "main phase timings should fit within elapsed_ms: pt={pt:?}, elapsed={}",
        rep.elapsed_ms
    );

    let ds = DiskDataset::open_with_options(
        &out_dir,
        1,
        DiskOptions {
            verify_on_open: VerifyOnOpenMode::Full,
            enable_ifa: true,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    drop(ds);
}

#[test]
fn parallel_rcic_matches_serial_bytes_and_rejects_unsorted_cross_batch() {
    use rena_storage::cold::format::{
        RcicWriteParams, FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE,
    };
    use rena_storage::cold::writer::write_rcic_from_sorted;
    use rena_storage::cold::writer_par::write_rcic_from_sorted_parallel;
    use rena_storage::index::{Rec24, Rec32};

    let dir = tempfile::tempdir().unwrap();
    let n = 4_500u64; // > 35 满块，覆盖跨批 prev_global 校验
    let mut spo: Vec<Rec24> = (1..=n).map(|i| Rec24::new(i, 1, i + 10)).collect();
    let mut pos: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    let mut osp: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.c, r.a, r.b)).collect();
    spo.sort_unstable();
    pos.sort_unstable();
    osp.sort_unstable();

    let mut gspo: Vec<Rec32> = (1..=400u64).map(|i| Rec32::new(100, i, 2, i + 5)).collect();
    let mut gosp: Vec<Rec32> = gspo
        .iter()
        .map(|r| Rec32::new(r.g, r.c, r.a, r.b))
        .collect();
    let mut gpos: Vec<Rec32> = gspo
        .iter()
        .map(|r| Rec32::new(r.g, r.b, r.c, r.a))
        .collect();
    gspo.sort_unstable();
    gosp.sort_unstable();
    gpos.sort_unstable();
    let summaries = vec![(100u64, gspo.len() as u64)];
    let params = RcicWriteParams {
        flags: FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 0,
        gspo_pages: 0,
        spo_digest: 0,
        gspo_digest: 0,
    };

    let p_ser = dir.path().join("ser.rci");
    let p_par1 = dir.path().join("par1.rci");
    let p_par4 = dir.path().join("par4.rci");
    write_rcic_from_sorted(
        &dir.path().join("ser.rci.tmp"),
        &p_ser,
        &params,
        spo.len() as u64,
        gspo.len() as u64,
        &summaries,
        spo.iter().copied().map(Ok),
        pos.iter().copied().map(Ok),
        osp.iter().copied().map(Ok),
        gspo.iter().copied().map(Ok),
        gosp.iter().copied().map(Ok),
        gpos.iter().copied().map(Ok),
    )
    .unwrap();
    write_rcic_from_sorted_parallel(
        &dir.path().join("par1.rci.tmp"),
        &p_par1,
        &params,
        spo.len() as u64,
        gspo.len() as u64,
        &summaries,
        spo.iter().copied().map(Ok),
        pos.iter().copied().map(Ok),
        osp.iter().copied().map(Ok),
        gspo.iter().copied().map(Ok),
        gosp.iter().copied().map(Ok),
        gpos.iter().copied().map(Ok),
        1,
    )
    .unwrap();
    write_rcic_from_sorted_parallel(
        &dir.path().join("par4.rci.tmp"),
        &p_par4,
        &params,
        spo.len() as u64,
        gspo.len() as u64,
        &summaries,
        spo.iter().copied().map(Ok),
        pos.iter().copied().map(Ok),
        osp.iter().copied().map(Ok),
        gspo.iter().copied().map(Ok),
        gosp.iter().copied().map(Ok),
        gpos.iter().copied().map(Ok),
        4,
    )
    .unwrap();
    let bytes_ser = std::fs::read(&p_ser).unwrap();
    assert_eq!(std::fs::read(&p_par1).unwrap(), bytes_ser);
    assert_eq!(std::fs::read(&p_par4).unwrap(), bytes_ser);
    assert_no_tmp_entries(dir.path(), "after par rcic");

    // 空命名图段对比（named_count == 0）
    let p_es = dir.path().join("es.rci");
    let p_ep = dir.path().join("ep.rci");
    write_rcic_from_sorted(
        &dir.path().join("es.rci.tmp"),
        &p_es,
        &params,
        spo.len() as u64,
        0,
        &[],
        spo.iter().copied().map(Ok),
        pos.iter().copied().map(Ok),
        osp.iter().copied().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
    )
    .unwrap();
    write_rcic_from_sorted_parallel(
        &dir.path().join("ep.rci.tmp"),
        &p_ep,
        &params,
        spo.len() as u64,
        0,
        &[],
        spo.iter().copied().map(Ok),
        pos.iter().copied().map(Ok),
        osp.iter().copied().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
        4,
    )
    .unwrap();
    assert_eq!(std::fs::read(&p_ep).unwrap(), std::fs::read(&p_es).unwrap());

    // 跨批乱序（threads=1 时 batch_blocks=32，4096 精确跨第 1->2 批边界）必须返回 Err 且零临时文件残留
    let mut bad_spo = spo.clone();
    bad_spo[4096] = bad_spo[4095];
    let err = write_rcic_from_sorted_parallel(
        &dir.path().join("bad1.rci.tmp"),
        &dir.path().join("bad1.rci"),
        &params,
        bad_spo.len() as u64,
        0,
        &[],
        bad_spo.iter().copied().map(Ok),
        pos.iter().copied().map(Ok),
        osp.iter().copied().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
        1,
    );
    assert!(err.is_err());
    assert_no_tmp_entries(dir.path(), "after bad1 rcic");

    // 多线程跨批乱序（threads=4 时 batch_blocks=128，16_384 精确跨第 1->2 批边界）
    let n_mt = 16_500u64;
    let mut bad_mt: Vec<Rec24> = (1..=n_mt).map(|i| Rec24::new(10, i, i * 2)).collect();
    bad_mt[16_384] = bad_mt[16_383];
    let err_mt = write_rcic_from_sorted_parallel(
        &dir.path().join("bad4.rci.tmp"),
        &dir.path().join("bad4.rci"),
        &params,
        bad_mt.len() as u64,
        0,
        &[],
        bad_mt.iter().copied().map(Ok),
        bad_mt.iter().copied().map(Ok),
        bad_mt.iter().copied().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
        4,
    );
    assert!(err_mt.is_err());
    assert_no_tmp_entries(dir.path(), "after bad4 rcic");
}

#[test]
fn bulk_load_tight_64mb_mixed_and_verify_full() {
    let tmp_root = tempfile::tempdir().unwrap();
    let out_root = tempfile::tempdir().unwrap();
    let input_path = tmp_root.path().join("mixed_tight.nq");
    let out_dir = out_root.path().join("db");
    let spill_dir = tmp_root.path().join("spill");

    let mut body = String::with_capacity(512 * 1024);
    // 稠密主语 >= 51 条出边触发 .rds
    for i in 0..60u32 {
        body.push_str(&format!(
            "<http://ex.org/dense> <http://ex.org/dp/{i}> \"dv{i}\" .\n"
        ));
    }
    // 批量默认图三元组（含重复、内联标量、lang、长字面量与 bnode）
    for i in 0..2_000u32 {
        body.push_str(&format!(
            "<http://ex.org/s/{i}> <http://ex.org/p/{}> \"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
            i % 13
        ));
        if i % 4 == 0 {
            // 故意重复以验证精确去重
            body.push_str(&format!(
                "<http://ex.org/s/{i}> <http://ex.org/p/{}> \"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
                i % 13
            ));
        }
        body.push_str(&format!(
            "<http://ex.org/s/{i}> <http://ex.org/label> \"label-{i}\"@en .\n"
        ));
    }
    // 具名图四元组
    for i in 0..1_000u32 {
        body.push_str(&format!(
            "<http://ex.org/ns/{i}> <http://ex.org/np/{}> \"v-{i}\" <http://ex.org/g/{}> .\n",
            i % 7,
            i % 5
        ));
    }
    // RDF 1.2 TripleTerm + rdf:reifies
    for i in 0..16u32 {
        body.push_str(&format!(
            "<http://ex.org/c/{i}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
             <<( <http://ex.org/ts/{i}> <http://ex.org/tp> \"o-{i}\" )>> .\n"
        ));
    }
    std::fs::write(&input_path, body).unwrap();

    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out_dir.clone(),
        inputs: vec![input_path],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 64,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: Some(spill_dir.clone()),
    })
    .unwrap();

    // 60 + 2000 + 2000 + 16 = 4076 唯一默认图三元组；1000 唯一具名图四元组
    assert_eq!(rep.unique_default_triples, 4_076);
    assert_eq!(rep.unique_named_quads, 1_000);
    assert!(rep.triple_terms >= 16);
    for seg in [
        "cold_dict_c1_1.rdi",
        "cold_tt_c1_1.rtt",
        "cold_ix_c1_1.rci",
        "cold_rix_c1_1.rrx",
        "cold_dense_c1_1.rds",
    ] {
        assert!(out_dir.join(seg).exists(), "missing cold segment {seg}");
    }
    assert_no_tmp_entries(&out_dir, "tight target dir");
    assert_no_tmp_entries(&spill_dir, "tight spill dir");
}
