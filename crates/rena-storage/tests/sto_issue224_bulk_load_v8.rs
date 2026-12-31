//! Issue `#224` Wave B（`RENA-STORE-I224-02..03`）离线 `bulk-load v8` 冲刺综合集成测试。

use rena_rdf::term::Term;
use rena_storage::cold::format::{RcicWriteParams, FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE};
use rena_storage::cold::writer::write_rcic_from_sorted;
use rena_storage::cold::writer_par::RcicStreamingWriter;
use rena_storage::error::StorageError;
use rena_storage::index::{Rec24, Rec32};
use rena_storage::v8::manifest::{manifest_file_name, V8Manifest};
use rena_storage::{
    bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify, Dataset, DiskDataset,
    DiskOptions, Graph, VerifyOnOpenMode,
};
use std::collections::BTreeSet;
use std::path::Path;

fn assert_no_tmp_entries(dir: &Path, ctx: &str) {
    if !dir.exists() {
        return;
    }
    for ent in std::fs::read_dir(dir).unwrap() {
        let name = ent.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp") && !name.starts_with(".bulk_load_tmp_"),
            "{ctx}: unexpected leftover temp entry {name}"
        );
    }
}

fn collect_all_triples(ds: &DiskDataset) -> BTreeSet<(String, String, String)> {
    let g = ds.default_graph().unwrap();
    g.quads(None, None, None)
        .map(|q| (format!("{:?}", q.s), q.p.0, format!("{:?}", q.o)))
        .collect()
}

fn collect_named_quads(ds: &DiskDataset) -> BTreeSet<(String, String, String, String)> {
    let g = ds.default_graph().unwrap();
    let names: Vec<_> = g.named_graphs().collect();
    let mut out = BTreeSet::new();
    for ng in names {
        for q in g.quads_in_graph(&ng, None, None, None) {
            out.insert((
                ng.0.clone(),
                format!("{:?}", q.s),
                q.p.0,
                format!("{:?}", q.o),
            ));
        }
    }
    out
}

#[test]
fn t1_prefix_2hit_bsbm_noise_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("bsbm_noise.nt");
    let mut body = String::with_capacity(2 * 1024 * 1024);
    // 25,000 条含互异 ':' / '/' 的 review 单例噪声字面量
    for i in 0..25_000u32 {
        body.push_str(&format!(
            "<http://bsbm.example/review/{i}> <http://bsbm.example/meta/text> \
             \"review-{i}: http://noise-{i}.invalid/page/{i}#frag\" .\n"
        ));
    }
    // 10 个高频真实命名空间（各 200 条）
    let mut raw_iri_bytes = 0u64;
    for ns in 0..10u32 {
        let pfx = format!("http://bsbm.example/catalog/ns{ns:02}/product-family/");
        for j in 0..200u32 {
            let s = format!("{pfx}item-{j:04}");
            raw_iri_bytes += s.len() as u64;
            body.push_str(&format!(
                "<{s}> <http://bsbm.example/catalog/prop/title> \"p-{ns}-{j}\" .\n"
            ));
        }
    }
    std::fs::write(&src, body).unwrap();

    let out = tmp.path().join("db_t1");
    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out.clone(),
        inputs: vec![src],
        format: BulkLoadFormat::NTriples,
        tenant: 1,
        memory_budget_mb: 256,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap();
    assert_eq!(rep.unique_default_triples, 27_000);
    assert_no_tmp_entries(&out, "t1");

    let mf_bytes = std::fs::read(out.join(manifest_file_name(1, 1))).unwrap();
    let mf = V8Manifest::decode(&mf_bytes).unwrap();
    for ns in 0..10u32 {
        let expected = format!("http://bsbm.example/catalog/ns{ns:02}/product-family/");
        assert!(
            mf.prefixes.contains(&expected),
            "missing hot prefix {expected}; selected={:?}",
            &mf.prefixes[..mf.prefixes.len().min(20)]
        );
    }
    let noise_pfxs = mf.prefixes.iter().filter(|p| p.contains("noise-")).count();
    assert_eq!(noise_pfxs, 0, "singleton noise leaked into prefixes");
    assert!(raw_iri_bytes > 0);
}

#[test]
fn t2_fast_pred_overflow_over_4096_and_flat_vs_fallback_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("overflow_4200.nq");
    let mut body = String::with_capacity(1024 * 1024);
    // 4,200 个唯一谓词（跨过 MAX_FAST_PREDS = 4,096 溢出边界）
    for p in 0..4_200u32 {
        body.push_str(&format!(
            "<http://ex.org/s/{}> <http://ex.org/p/{p:04}> \"v{p}\" .\n",
            p % 50
        ));
    }
    // 稠密主语（55 条出边 -> 触发 IFA cold_dense）
    for i in 0..55u32 {
        body.push_str(&format!(
            "<http://ex.org/dense> <http://ex.org/p/0001> <http://ex.org/o/{i}> .\n"
        ));
    }
    // 具名图 + 内联标量（整数/布尔/短串）
    for i in 0..100u32 {
        let g = if i % 2 == 0 {
            "http://ex.org/gA"
        } else {
            "http://ex.org/gB"
        };
        body.push_str(&format!(
            "<http://ex.org/ns/{i}> <http://ex.org/p/0002> \"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer> <{g}> .\n"
        ));
        body.push_str(&format!(
            "<http://ex.org/ns/{i}> <http://ex.org/p/0003> \"inline17to22-{i:06}\" <{g}> .\n"
        ));
    }
    // RDF 1.2 TripleTerm + rdf:reifies
    body.push_str(
        "<http://ex.org/r1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
         <<( <http://ex.org/ts> <http://ex.org/tp> \"to\" )>> .\n",
    );
    std::fs::write(&src, body).unwrap();

    let out_pipe = tmp.path().join("db_1024");
    let out_tight = tmp.path().join("db_64");
    let rep_1024 = bulk_load_v8(BulkLoadConfig {
        dir: out_pipe.clone(),
        inputs: vec![src.clone()],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 1024,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap();
    let rep_64 = bulk_load_v8(BulkLoadConfig {
        dir: out_tight.clone(),
        inputs: vec![src],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 64,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap();
    assert_eq!(rep_1024.unique_default_triples, 4_256);
    assert_eq!(rep_64.unique_default_triples, 4_256);
    assert_eq!(rep_1024.unique_named_quads, 200);
    assert_eq!(rep_64.unique_named_quads, 200);
    assert_no_tmp_entries(&out_pipe, "db_1024");
    assert_no_tmp_entries(&out_tight, "db_64");

    let open_opts = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Full,
        enable_ifa: true,
        ..DiskOptions::default()
    };
    let ds1 = DiskDataset::open_with_options(&out_pipe, 1, open_opts).unwrap();
    let ds2 = DiskDataset::open_with_options(&out_tight, 1, open_opts).unwrap();
    assert_eq!(collect_all_triples(&ds1), collect_all_triples(&ds2));
    assert_eq!(collect_named_quads(&ds1), collect_named_quads(&ds2));
    assert_eq!(
        ds1.default_graph().unwrap().count_all_triples(),
        ds2.default_graph().unwrap().count_all_triples()
    );
    // 校验 POS / OSP 点查路径（如 dense 主语与溢出谓词 p/4199）
    let p_ov = rena_rdf::term::NamedNode::new("http://ex.org/p/4199");
    assert_eq!(
        ds1.default_graph()
            .unwrap()
            .quads(None, Some(&p_ov), None)
            .count(),
        1
    );
    assert_eq!(
        ds2.default_graph()
            .unwrap()
            .quads(None, Some(&p_ov), None)
            .count(),
        1
    );
    let dense_s = Term::NamedNode(rena_rdf::term::NamedNode::new("http://ex.org/dense"));
    assert_eq!(
        ds1.default_graph()
            .unwrap()
            .quads(Some(&dense_s), None, None)
            .count(),
        55
    );
    let rds_1024 = std::fs::read(out_pipe.join("cold_dense_c1_1.rds")).unwrap();
    let rds_64 = std::fs::read(out_tight.join("cold_dense_c1_1.rds")).unwrap();
    assert_eq!(rds_1024.len(), rds_64.len());
    assert_eq!(&rds_1024[0..8], &rds_64[0..8]);
    assert_eq!(
        u64::from_le_bytes(rds_1024[40..48].try_into().unwrap()),
        u64::from_le_bytes(rds_64[40..48].try_into().unwrap())
    );
    assert_eq!(u64::from_le_bytes(rds_1024[40..48].try_into().unwrap()), 51);
}

#[test]
fn t3_rcic_direct_slice_and_single_pack_sha256_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let mut spo: Vec<Rec24> = Vec::with_capacity(600);
    for i in 0..600u64 {
        let s = 1 + (i / 3);
        let p = 1 + (i % 7);
        let o = if i % 4 == 0 {
            0xB000_0000_0000_0000u64 | (i + 1)
        } else {
            1000 + i
        };
        spo.push(Rec24::new(s, p, o));
    }
    spo.sort_unstable();
    let mut pos: Vec<Rec24> = spo.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    pos.sort_unstable();
    let mut osp: Vec<Rec24> = pos.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    osp.sort_unstable();

    let mut gspo: Vec<Rec32> = Vec::with_capacity(400);
    for i in 0..400u64 {
        let g = if i < 200 { 10 } else { 20 };
        gspo.push(Rec32::new(g, 1 + (i / 2), 1 + (i % 5), 500 + i));
    }
    gspo.sort_unstable();
    let mut gosp: Vec<Rec32> = gspo
        .iter()
        .map(|r| Rec32::new(r.g, r.c, r.a, r.b))
        .collect();
    gosp.sort_unstable();
    let mut gpos: Vec<Rec32> = gosp
        .iter()
        .map(|r| Rec32::new(r.g, r.c, r.a, r.b))
        .collect();
    gpos.sort_unstable();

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
    let summaries = [(10u64, 200u64), (20u64, 200u64)];
    let p_serial = tmp.path().join("serial.rci");
    let p_stream = tmp.path().join("stream.rci");
    write_rcic_from_sorted(
        &tmp.path().join("serial.rci.tmp"),
        &p_serial,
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

    let mut w = RcicStreamingWriter::create(
        &tmp.path().join("stream.rci.tmp"),
        &p_stream,
        &params,
        spo.len() as u64,
        gspo.len() as u64,
        &summaries,
        4,
    )
    .unwrap();
    w.write_section_slice_24(0, &spo).unwrap();
    w.write_section_slice_24(1, &pos).unwrap();
    w.write_section_slice_24(2, &osp).unwrap();
    w.write_section_slice_32(3, &gspo).unwrap();
    w.write_section_slice_32(4, &gosp).unwrap();
    w.write_section_slice_32(5, &gpos).unwrap();
    w.finish().unwrap();

    assert_eq!(
        std::fs::read(&p_serial).unwrap(),
        std::fs::read(&p_stream).unwrap()
    );

    // 跨块边界乱序须 Fail-Closed 拒收且析构零 .tmp 残留
    let mut bad = spo.clone();
    bad.swap(127, 128);
    let mut wb = RcicStreamingWriter::create(
        &tmp.path().join("bad.rci.tmp"),
        &tmp.path().join("bad.rci"),
        &params,
        bad.len() as u64,
        0,
        &[],
        4,
    )
    .unwrap();
    assert!(matches!(
        wb.write_section_slice_24(0, &bad),
        Err(StorageError::Corruption(_))
    ));
    drop(wb);
    assert_no_tmp_entries(tmp.path(), "t3_intra");

    // 跨线程子切片边界（bprev: 255/256, threads=4）乱序须 Fail-Closed 拒收
    let mut bad_sub = spo.clone();
    bad_sub.swap(255, 256);
    let mut w_sub = RcicStreamingWriter::create(
        &tmp.path().join("bad_sub.rci.tmp"),
        &tmp.path().join("bad_sub.rci"),
        &params,
        bad_sub.len() as u64,
        0,
        &[],
        4,
    )
    .unwrap();
    assert!(matches!(
        w_sub.write_section_slice_24(0, &bad_sub),
        Err(StorageError::Corruption(_))
    ));
    drop(w_sub);
    assert_no_tmp_entries(tmp.path(), "t3_subslice");

    // 多 macro-batch（threads=1, 32_800 > 32_768）逐字节全等与跨批乱序（32_767/32_768）拒收
    let mut big: Vec<Rec24> = (0..32_800u64)
        .map(|i| Rec24::new(1 + (i / 16), 1 + ((i / 4) % 4), 100 + i))
        .collect();
    big.sort_unstable();
    let mut big_pos: Vec<Rec24> = big.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    big_pos.sort_unstable();
    let mut big_osp: Vec<Rec24> = big_pos.iter().map(|r| Rec24::new(r.b, r.c, r.a)).collect();
    big_osp.sort_unstable();
    let big_serial = tmp.path().join("big_serial.rci");
    let big_stream = tmp.path().join("big_stream.rci");
    write_rcic_from_sorted(
        &tmp.path().join("big_serial.rci.tmp"),
        &big_serial,
        &params,
        big.len() as u64,
        0,
        &[],
        big.iter().copied().map(Ok),
        big_pos.iter().copied().map(Ok),
        big_osp.iter().copied().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
    )
    .unwrap();
    let mut w_big = RcicStreamingWriter::create(
        &tmp.path().join("big_stream.rci.tmp"),
        &big_stream,
        &params,
        big.len() as u64,
        0,
        &[],
        1,
    )
    .unwrap();
    w_big.write_section_slice_24(0, &big).unwrap();
    w_big.write_section_slice_24(1, &big_pos).unwrap();
    w_big.write_section_slice_24(2, &big_osp).unwrap();
    w_big.write_section_slice_32(3, &[]).unwrap();
    w_big.write_section_slice_32(4, &[]).unwrap();
    w_big.write_section_slice_32(5, &[]).unwrap();
    w_big.finish().unwrap();
    assert_eq!(
        std::fs::read(&big_serial).unwrap(),
        std::fs::read(&big_stream).unwrap()
    );
    let mut big_bad = big;
    big_bad.swap(32_767, 32_768);
    let mut w_big_bad = RcicStreamingWriter::create(
        &tmp.path().join("big_bad.rci.tmp"),
        &tmp.path().join("big_bad.rci"),
        &params,
        big_bad.len() as u64,
        0,
        &[],
        1,
    )
    .unwrap();
    assert!(matches!(
        w_big_bad.write_section_slice_24(0, &big_bad),
        Err(StorageError::Corruption(_))
    ));
    drop(w_big_bad);
    assert_no_tmp_entries(tmp.path(), "t3_macro");
}

#[test]
fn t4_separate_temp_dir_exdev_safe_and_tight_256mb_shuffled() {
    let tmp = tempfile::tempdir().unwrap();
    let spill = tempfile::tempdir().unwrap();
    let src = tmp.path().join("shuffled_256.nq");
    let mut lines = Vec::with_capacity(12_000);
    for i in 0..6_000u32 {
        lines.push(format!(
            "<http://ex.org/ent/{}> <http://ex.org/p/{}> \"str-payload-{}\" .\n",
            i % 500,
            i % 20,
            i % 300
        ));
        lines.push(format!(
            "<http://ex.org/ent/{}> <http://ex.org/gp/{}> \"val-{i}\" <http://ex.org/g/{}> .\n",
            i % 500,
            i % 10,
            i % 4
        ));
    }
    // 确定性乱序
    lines.sort_by_key(|l| {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in l.as_bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        h
    });
    std::fs::write(&src, lines.concat()).unwrap();

    let out = tmp.path().join("db_t4");
    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out.clone(),
        inputs: vec![src],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 256,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: Some(spill.path().to_path_buf()),
    })
    .unwrap();
    // lcm(500, 20, 300) = 1_500 -> 6_000 行精确去重为 1_500 条唯一默认三元组
    assert_eq!(rep.unique_default_triples, 1_500);
    assert_eq!(rep.unique_named_quads, 6_000);
    assert_no_tmp_entries(&out, "t4_out");
    assert_no_tmp_entries(spill.path(), "t4_spill");
    let phase_sum = rep
        .phase_timings
        .ingest_ms
        .saturating_add(rep.phase_timings.dict_emit_ms)
        .saturating_add(rep.phase_timings.index_emit_ms);
    assert!(
        phase_sum <= rep.elapsed_ms.saturating_add(64),
        "phase_sum={phase_sum} > elapsed_ms={}",
        rep.elapsed_ms
    );
}
