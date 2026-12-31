//! Issue `#195`（`RENA-STORAGE-I195-01`）离线极速外部排序 `bulk_load_v8` 验收测试集。

use rena_rdf::inline_term::{XSD_BOOLEAN, XSD_DATETIME, XSD_DOUBLE, XSD_INTEGER};
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::v8::manifest::{SegmentKind, V8Manifest, RMNF_FLAG_INLINE_SCALARS};
use rena_storage::v8::{SuperblockV8, SUPER_FMT_VERSION_V8};
use rena_storage::{
    bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify, Dataset, DiskDataset,
    DiskOptions, Graph, StorageError, VerifyOnOpenMode, WriteTx,
};
use std::collections::HashSet;
use std::sync::Arc;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn iri(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn opts_full() -> DiskOptions {
    DiskOptions {
        verify_on_open: VerifyOnOpenMode::Full,
        ..DiskOptions::default()
    }
}

#[test]
fn empty_load_initializes_valid_v8_and_supports_online_tx_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let empty_nt = tmp.path().join("empty.nt");
    std::fs::write(&empty_nt, "# empty input\n\n").unwrap();
    let out_dir = tmp.path().join("db_empty");

    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out_dir.clone(),
        inputs: vec![empty_nt],
        format: BulkLoadFormat::NTriples,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert_eq!(rep.input_quads, 0);
    assert_eq!(rep.unique_default_triples, 0);
    assert_eq!(rep.unique_named_quads, 0);

    let sb_bytes = std::fs::read(out_dir.join("superblock.dat")).unwrap();
    let sb = SuperblockV8::decode(&sb_bytes[16..]).unwrap();
    assert_eq!(sb.fmt, SUPER_FMT_VERSION_V8);
    assert_eq!(sb.generation, 1);
    assert_eq!(sb.last_ckpt, 1);
    assert_eq!(sb.alloc_floor, 1);
    let mf_bytes = std::fs::read(out_dir.join("manifest_c1_1.rmf")).unwrap();
    let mf = V8Manifest::decode(&mf_bytes).unwrap();
    assert!(mf.entries.iter().all(|e| e.kind != SegmentKind::ColdIx));

    let ds = DiskDataset::open_with_options(&out_dir, 1, opts_full()).unwrap();
    assert_eq!(ds.default_graph().unwrap().len(), 0);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            iri("http://ex.org/s"),
            nn("http://ex.org/p"),
            iri("http://ex.org/o"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);

    let ds2 = DiskDataset::open_with_options(&out_dir, 1, opts_full()).unwrap();
    assert_eq!(ds2.default_graph().unwrap().len(), 1);
}

#[test]
fn multi_format_bnode_scoping_dedup_empty_trig_graph_and_online_continuation() {
    let tmp = tempfile::tempdir().unwrap();
    let f1 = tmp.path().join("a.nt");
    let f2 = tmp.path().join("b.nq");
    let f3 = tmp.path().join("c.trig");
    let f4 = tmp.path().join("d.ttl");

    // 足够跨过并切块边界 + 重复三元组
    let mut nt_body = String::new();
    nt_body.push_str("_:shared <http://ex.org/p1> \"chunk0\" .\n");
    for i in 0..2000u32 {
        nt_body.push_str(&format!(
            "<http://ex.org/s/{i}> <http://ex.org/idx> \"{i}\" .\n"
        ));
    }
    nt_body.push_str("_:shared <http://ex.org/p2> \"chunk_tail\" .\n");
    nt_body.push_str("_:shared <http://ex.org/p2> \"chunk_tail\" .\n"); // 重复
    std::fs::write(&f1, nt_body).unwrap();

    // f2 同名 _:shared 必须隔离
    std::fs::write(
        &f2,
        "_:shared <http://ex.org/p1> \"from_f2\" <http://ex.org/g1> .\n\
         <http://ex.org/s/0> <http://ex.org/idx> \"0\" .\n",
    )
    .unwrap();

    // f3 TriG 含空具名图 + 非空具名图 + 默认图 PREFIX_DEF 前缀族
    std::fs::write(
        &f3,
        "PREFIX : <http://ex.org/>\n\
         GRAPH :emptyGraph {}\n\
         GRAPH :g2 { :ns :np \"nval\" }\n\
         :ts :tp \"tval\" .\n",
    )
    .unwrap();

    std::fs::write(
        &f4,
        "@prefix : <http://ex.org/> .\n:ttlS :ttlP \"hello\" .\n",
    )
    .unwrap();

    let out_dir = tmp.path().join("db_multi");
    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out_dir.clone(),
        inputs: vec![f1, f2, f3, f4],
        format: BulkLoadFormat::Auto,
        memory_budget_mb: 128,
        threads: 4,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert_eq!(rep.unique_default_triples, 2004);
    assert_eq!(rep.unique_named_quads, 2);

    let ds = DiskDataset::open_with_options(&out_dir, 1, opts_full()).unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 2004);
    let named: HashSet<String> = g.named_graphs().map(|x| x.0).collect();
    assert!(named.contains("http://ex.org/g1"));
    assert!(named.contains("http://ex.org/g2"));
    assert!(
        named.contains("http://ex.org/emptyGraph"),
        "空具名图必须写入 graphs_c1.dat 且不破坏 RCIC graph_summaries"
    );

    let q_p1: Vec<_> = g.quads(None, Some(&nn("http://ex.org/p1")), None).collect();
    let q_p2: Vec<_> = g.quads(None, Some(&nn("http://ex.org/p2")), None).collect();
    assert_eq!(q_p1.len(), 1);
    assert_eq!(q_p2.len(), 1);
    assert_eq!(q_p1[0].s, q_p2[0].s, "同文件跨分块同名 bnode 必须同一");

    let q_f2: Vec<_> = g
        .quads_in_graph(
            &nn("http://ex.org/g1"),
            None,
            Some(&nn("http://ex.org/p1")),
            None,
        )
        .collect();
    assert_eq!(q_f2.len(), 1);
    assert_ne!(q_f2[0].s, q_p1[0].s, "不同文件同名 bnode 必须隔离");

    // 批载后再行在线写入/删除与 checkpoint 闭环
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&q_p1[0]).unwrap();
        tx.insert(&Quad::triple(
            iri("http://ex.org/after"),
            nn("http://ex.org/p"),
            iri("http://ex.org/ok"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);
    let ds2 = DiskDataset::open_with_options(&out_dir, 1, opts_full()).unwrap();
    assert_eq!(ds2.default_graph().unwrap().len(), 2004);
}

#[test]
fn inline_scalars_on_off_and_rdf12_triple_terms_reifiers_roundtrip_full() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("rdf12_and_scalars.nq");
    let data = "\
<http://ex.org/s1> <http://ex.org/int> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n\
<http://ex.org/s1> <http://ex.org/dbl> \"3.5E0\"^^<http://www.w3.org/2001/XMLSchema#double> .\n\
<http://ex.org/s1> <http://ex.org/bool> \"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> .\n\
<http://ex.org/s1> <http://ex.org/dt> \"2026-12-19T12:00:00Z\"^^<http://www.w3.org/2001/XMLSchema#dateTime> .\n\
<http://ex.org/s1> <http://ex.org/short> \"tiny\" .\n\
<http://ex.org/s1> <http://ex.org/long> \"this-is-definitely-longer-than-22-bytes\" .\n\
<http://ex.org/s1> <http://ex.org/lang> \"مرحبا\"@ar--rtl .\n\
<http://ex.org/c1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <http://ex.org/outer> <http://ex.org/wraps> <<( <http://ex.org/a> <http://ex.org/inner> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> )>> )>> .\n\
<http://ex.org/c2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( _:bnLeaf <http://ex.org/p> \"leafLit\"@en )>> <http://ex.org/gRix> .\n";
    std::fs::write(&src, data).unwrap();

    for inline_on in [true, false] {
        let dir = tmp.path().join(format!("db_inline_{inline_on}"));
        let rep = bulk_load_v8(BulkLoadConfig {
            dir: dir.clone(),
            inputs: vec![src.clone()],
            format: BulkLoadFormat::NQuads,
            inline_scalars: inline_on,
            verify: BulkLoadVerify::Full,
            ..BulkLoadConfig::default()
        })
        .unwrap();
        assert_eq!(rep.unique_default_triples, 8);
        assert_eq!(rep.unique_named_quads, 1);
        assert!(rep.triple_terms >= 3);
        assert!(dir.join("tt.dat").exists());
        assert!(dir.join("rix.dat").exists());
        assert!(dir.join("cold_tt_c1_1.rtt").exists());
        assert!(dir.join("cold_rix_c1_1.rrx").exists());

        let mf_bytes = std::fs::read(dir.join("manifest_c1_1.rmf")).unwrap();
        let mf = V8Manifest::decode(&mf_bytes).unwrap();
        assert_eq!((mf.flags & RMNF_FLAG_INLINE_SCALARS) != 0, inline_on);

        let ds = DiskDataset::open_with_options(&dir, 1, opts_full()).unwrap();
        let g = ds.default_graph().unwrap();
        assert_eq!(g.len(), 8);
        let inner_tt = Term::Triple(Arc::new(TripleTerm::new(
            iri("http://ex.org/a"),
            nn("http://ex.org/inner"),
            Term::Literal(Literal {
                lexical: "42".into(),
                datatype: Some(nn(XSD_INTEGER)),
                lang: None,
                dir: None,
            }),
        )));
        let outer_tt = Term::Triple(Arc::new(TripleTerm::new(
            iri("http://ex.org/outer"),
            nn("http://ex.org/wraps"),
            inner_tt,
        )));
        let reifiers = ds.reifier_lookup(&outer_tt).unwrap();
        assert_eq!(reifiers, vec![iri("http://ex.org/c1")]);

        let lang_q: Vec<_> = g
            .quads(None, Some(&nn("http://ex.org/lang")), None)
            .collect();
        assert_eq!(
            lang_q[0].o,
            Term::Literal(Literal {
                lexical: "مرحبا".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            })
        );
        let _ = (XSD_BOOLEAN, XSD_DATETIME, XSD_DOUBLE);
    }
}

#[test]
fn ifa_on_off_version_12_basic_and_fail_closed_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let dense_nt = tmp.path().join("dense.nt");
    let mut s = String::new();
    for i in 0..55u32 {
        s.push_str(&format!(
            "<http://ex.org/hub> <http://ex.org/rel> <http://ex.org/n/{i}> .\n"
        ));
    }
    std::fs::write(&dense_nt, s).unwrap();

    // 1. IFA on vs off
    let d_on = tmp.path().join("db_ifa_on");
    bulk_load_v8(BulkLoadConfig {
        dir: d_on.clone(),
        inputs: vec![dense_nt.clone()],
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert!(d_on.join("cold_dense_c1_1.rds").exists());

    let d_off = tmp.path().join("db_ifa_off");
    bulk_load_v8(BulkLoadConfig {
        dir: d_off.clone(),
        inputs: vec![dense_nt.clone()],
        enable_ifa: false,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert!(!d_off.join("cold_dense_c1_1.rds").exists());

    // 2. VERSION "1.2-basic" 尾部指令拒收
    let bad_basic = tmp.path().join("basic.nt");
    std::fs::write(
        &bad_basic,
        "<http://ex.org/s> <http://ex.org/p> <<( <http://ex.org/a> <http://ex.org/b> <http://ex.org/c> )>> .\nVERSION \"1.2-basic\"\n",
    )
    .unwrap();
    let temp_work = tmp.path().join("tmp_err_cleanup");
    let err = bulk_load_v8(BulkLoadConfig {
        dir: tmp.path().join("db_basic_err"),
        inputs: vec![bad_basic],
        temp_dir: Some(temp_work.clone()),
        ..BulkLoadConfig::default()
    })
    .unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Io(_) | StorageError::Corruption(_) | StorageError::Rdf(_)
        ),
        "got {err:?}"
    );
    if temp_work.exists() {
        assert_eq!(std::fs::read_dir(&temp_work).unwrap().count(), 0);
    }

    // 3. budget < 64 fail-fast
    let err_budget = bulk_load_v8(BulkLoadConfig {
        dir: tmp.path().join("db_small_budget"),
        inputs: vec![dense_nt.clone()],
        memory_budget_mb: 32,
        ..BulkLoadConfig::default()
    })
    .unwrap_err();
    assert!(matches!(err_budget, StorageError::Corruption(_)));

    // 4. 非空目录 fail-closed（既有数据库及任意非空残余目录均拒绝覆盖）
    let sb_before = std::fs::read(d_on.join("superblock.dat")).unwrap();
    let err_nonempty = bulk_load_v8(BulkLoadConfig {
        dir: d_on.clone(),
        inputs: vec![dense_nt.clone()],
        ..BulkLoadConfig::default()
    })
    .unwrap_err();
    assert!(matches!(err_nonempty, StorageError::Corruption(_)));
    assert_eq!(
        std::fs::read(d_on.join("superblock.dat")).unwrap(),
        sb_before
    );

    let d_residual = tmp.path().join("db_residual");
    std::fs::create_dir_all(&d_residual).unwrap();
    let user_file = d_residual.join("str_store.dat");
    std::fs::write(&user_file, b"keep-existing-bytes").unwrap();
    let err_residual = bulk_load_v8(BulkLoadConfig {
        dir: d_residual,
        inputs: vec![dense_nt],
        ..BulkLoadConfig::default()
    })
    .unwrap_err();
    assert!(matches!(err_residual, StorageError::Corruption(_)));
    assert_eq!(std::fs::read(&user_file).unwrap(), b"keep-existing-bytes");
}
