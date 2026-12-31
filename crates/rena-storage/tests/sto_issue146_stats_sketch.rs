//! Issue `#146` 存储统计摘要集成测试（`DiskGraph` 与 `MemoryGraph` 同构 MCV + `0xB..=0xE` 直方图）。

use rena_rdf::inline_term::{
    encode_inline_f64, encode_inline_i64, format_canonical_double, INLINE_DBL_NEG_SUB_ZERO_ID,
    INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_ZERO_ID, XSD_DOUBLE, XSD_INTEGER,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{
    encode_inline_term_for_sketch, Dataset, DiskDataset, Graph, MemoryDataset, RawInlineSketch,
    RawSpaceSaving, WriteTx, STATS_MCV_K,
};

fn iri(s: &str) -> NamedNode {
    NamedNode::new(format!("https://ex.dev/{s}"))
}

fn lit_int(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

fn lit_dbl(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new(XSD_DOUBLE)),
        lang: None,
        dir: None,
    })
}

#[test]
fn disk_and_memory_raw_stats_sketches_parity_and_mcv_precision() {
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 1).unwrap();
    let mem = MemoryDataset::new(1);

    let p_type = iri("type");
    let p_score = iri("score");
    let p_temp = iri("temp");
    let g_named = iri("g1");

    let write_all = |tx: &mut dyn WriteTx| {
        // 极端倾斜：120 次 Person, 5 次 Admin, 1 次 Ghost (distinct <= 32 -> error == 0)
        for i in 0..120 {
            tx.insert(&Quad::triple(
                Term::NamedNode(iri(&format!("s{i}"))),
                p_type.clone(),
                Term::NamedNode(iri("Person")),
            ))
            .unwrap();
        }
        for i in 0..5 {
            tx.insert(&Quad::triple(
                Term::NamedNode(iri(&format!("a{i}"))),
                p_type.clone(),
                Term::NamedNode(iri("Admin")),
            ))
            .unwrap();
        }
        tx.insert(&Quad::triple(
            Term::NamedNode(iri("g0")),
            p_type.clone(),
            Term::NamedNode(iri("Ghost")),
        ))
        .unwrap();

        // 200 个规范整数与含负/零/正规范浮点数（确保 DiskDataset 按 v7 内联存盘对拍）
        for i in 0..200 {
            tx.insert(&Quad::triple(
                Term::NamedNode(iri(&format!("n{i}"))),
                p_score.clone(),
                lit_int(&i.to_string()),
            ))
            .unwrap();
        }
        for v in [-10.0f64, -5.0, 0.0, 1.0, 5.0, 10.0] {
            let s = format_canonical_double(v).unwrap();
            tx.insert(&Quad::triple(
                Term::NamedNode(iri(&format!("d{v}"))),
                p_temp.clone(),
                lit_dbl(&s),
            ))
            .unwrap();
        }
        // 命名图内独立分桶
        tx.insert(&Quad {
            g: Some(g_named.clone()),
            s: Term::NamedNode(iri("ns1")),
            p: p_type.clone(),
            o: Term::NamedNode(iri("NamedOnly")),
        })
        .unwrap();
    };

    let mut dtx = disk.begin_write().unwrap();
    write_all(&mut *dtx);
    dtx.commit().unwrap();

    let mut mtx = mem.begin_write().unwrap();
    write_all(&mut *mtx);
    mtx.commit().unwrap();

    let d_raw = disk.default_graph().unwrap().raw_stats().unwrap();
    let m_raw = mem.default_graph().unwrap().raw_stats().unwrap();

    for raw in [&d_raw, &m_raw] {
        let sk_type = &raw.default_graph.object_sketches[&p_type];
        assert!(
            sk_type.inline_histograms.is_empty(),
            "IRI-only predicate allocates no histogram"
        );
        assert_eq!(sk_type.mcv.len(), 3);
        assert_eq!(sk_type.mcv[0].count, 120);
        assert_eq!(sk_type.mcv[0].error, 0);
        assert_eq!(sk_type.mcv[1].count, 5);
        assert_eq!(sk_type.mcv[2].count, 1);

        let sk_score = &raw.default_graph.object_sketches[&p_score];
        assert_eq!(sk_score.mcv.len(), STATS_MCV_K);
        assert_eq!(sk_score.inline_histograms.len(), 1);
        let h_int = &sk_score.inline_histograms[0];
        let f_half = h_int.estimate_range_fraction(
            encode_inline_i64(0).unwrap(),
            encode_inline_i64(99).unwrap(),
        );
        assert!(f_half > 0.35 && f_half < 0.65, "int half fraction={f_half}");
        let pt_int = encode_inline_i64(42).unwrap();
        let f_pt_int = h_int.estimate_range_fraction(pt_int, pt_int);
        assert!(
            f_pt_int > 0.0 && f_pt_int < 0.25,
            "int point fraction={f_pt_int}"
        );

        let sk_temp = &raw.default_graph.object_sketches[&p_temp];
        assert_eq!(sk_temp.inline_histograms.len(), 1);
        let h_dbl = &sk_temp.inline_histograms[0];
        assert_eq!(
            h_dbl.estimate_range_fraction(INLINE_DBL_NEG_SUB_ZERO_ID + 1, INLINE_DBL_ZERO_ID - 1),
            0.0
        );
        let pt_dbl = encode_inline_f64(3.5).unwrap();
        let f_pt_dbl = h_dbl.estimate_range_fraction(pt_dbl, pt_dbl);
        assert!(
            f_pt_dbl > 0.0 && f_pt_dbl < 0.25,
            "dbl point fraction={f_pt_dbl}"
        );
        let f_pos = h_dbl.estimate_range_fraction(
            INLINE_DBL_POS_ABOVE_ZERO_ID,
            encode_inline_f64(10.0).unwrap(),
        );
        assert!(f_pos > 0.25 && f_pos < 0.85, "dbl pos fraction={f_pos}");

        let named_sk = &raw.named[&g_named.0].object_sketches[&p_type];
        assert_eq!(named_sk.mcv[0].count, 1);
    }
}

#[test]
fn stats_sketch_lazy_alloc_eviction_and_noncanonical_unit() {
    let mut ss = RawSpaceSaving::new();
    for _ in 0..40 {
        ss.observe(1u64);
    }
    for k in 2..=8u64 {
        ss.observe(k);
    }
    let small = ss.into_sorted_entries(47);
    assert_eq!(small[0], (1, 40, 0));
    assert!(small.iter().all(|&(_, _, err)| err == 0));

    let mut big = RawSpaceSaving::new();
    for _ in 0..400 {
        big.observe(777u64);
    }
    for k in 0..100u64 {
        big.observe(k);
    }
    let capped = big.into_sorted_entries(500);
    assert_eq!(capped.len(), STATS_MCV_K);
    assert_eq!(capped[0].0, 777);
    assert!(capped.iter().map(|e| e.1).sum::<u64>() <= 500);

    let mut sk = RawInlineSketch::new();
    sk.observe(0xA000_0000_0000_0001);
    assert!(!sk.has_alloc());
    assert_eq!(
        encode_inline_term_for_sketch(&lit_int("01")),
        encode_inline_i64(1)
    );
    assert_eq!(
        encode_inline_term_for_sketch(&lit_dbl("-0.0")),
        Some(INLINE_DBL_ZERO_ID)
    );

    let mem = MemoryDataset::new(1);
    let mut tx = mem.begin_write().unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(iri("nc1")),
        iri("nc_int"),
        lit_int("01"),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(iri("nc2")),
        iri("nc_dbl"),
        lit_dbl("-0.0"),
    ))
    .unwrap();
    tx.commit().unwrap();
    let raw = mem.default_graph().unwrap().raw_stats().unwrap();
    assert_eq!(
        raw.default_graph.object_sketches[&iri("nc_int")].inline_histograms[0].min_id,
        encode_inline_i64(1).unwrap()
    );
    assert_eq!(
        raw.default_graph.object_sketches[&iri("nc_dbl")].inline_histograms[0].min_id,
        INLINE_DBL_ZERO_ID
    );
}
